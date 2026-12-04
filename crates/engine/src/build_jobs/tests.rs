//! Tests run with a temporary store root and fake commands (`sh -c`, `sleep`); no Cargo, no
//! network. The detached supervisor is exercised for real: the test binary re-enters itself as
//! `build-job-supervise <id>` (see [`supervisor_entry`]).

#![allow(clippy::cloned_ref_to_slice_refs)] // assert_eq! against one-element array literals
#![allow(clippy::disallowed_methods)] // test repositories are built with plain `git`

use super::*;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// The local executor spawns `current_exe() build-job-supervise <id>`; in this test binary that
/// is the test harness, so intercept the argument before it parses its own.
#[ctor::ctor(unsafe)]
fn supervisor_entry() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("build-job-supervise") {
        let dir = std::env::var_os("MAST_BUILD_JOBS_DIR")
            .map(PathBuf::from)
            .expect("MAST_BUILD_JOBS_DIR");
        std::process::exit(supervise(&dir, &args[2]));
    }
}

struct FakeDisk(Mutex<f64>);
impl DiskProbe for FakeDisk {
    fn free_gib(&self, _: &HostProfile) -> Result<f64, String> {
        Ok(*self.0.lock().unwrap())
    }
}

#[derive(Default)]
struct RecordingWake {
    sent: Mutex<Vec<(String, String, String)>>,
    fail: AtomicBool,
    /// Every delivery attempt, failed or not.
    attempts: std::sync::atomic::AtomicUsize,
}
impl WakeSink for RecordingWake {
    fn deliver(&self, chat: &str, text: &str, id: &str) -> Result<(), String> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("chat busy".into());
        }
        self.sent
            .lock()
            .unwrap()
            .push((chat.into(), text.into(), id.into()));
        Ok(())
    }
}

#[derive(Default)]
struct FakeExecutor {
    started: Mutex<Vec<(String, String)>>,
    envs: Mutex<HashMap<String, Vec<(String, String)>>>,
    done: Mutex<HashMap<String, i32>>,
    /// The supervisor's own `reason` for a job's exit record (`cancel` for any TERM it was sent).
    exit_reasons: Mutex<HashMap<String, String>>,
    stopped: Mutex<Vec<String>>,
    /// `(job id, attempt)` of every stop call, including failed ones.
    stop_calls: Mutex<Vec<(String, u32)>>,
    /// The next this many stop calls fail without signalling anything.
    stop_errors: std::sync::atomic::AtomicU32,
    busy: AtomicBool,
    /// Slots whose start the host refuses as busy (the others work).
    busy_slots: Mutex<std::collections::HashSet<String>>,
    /// Runs inside `start`, after the job was claimed (a cancel arriving in the start window).
    on_start: Mutex<Option<Box<dyn Fn() + Send>>>,
}
impl FakeExecutor {
    fn finish(&self, id: &str, code: i32) {
        self.done.lock().unwrap().insert(id.into(), code);
    }
    fn started_ids(&self) -> Vec<String> {
        self.started
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }
}
impl Executor for FakeExecutor {
    fn start(&self, ctx: &StartCtx<'_>) -> Result<Started, StartError> {
        if let Some(hook) = self.on_start.lock().unwrap().as_ref() {
            hook();
        }
        if self.busy.load(Ordering::SeqCst)
            || self.busy_slots.lock().unwrap().contains(&ctx.slot.name)
        {
            return Err(StartError::Busy("slot busy".into()));
        }
        self.started
            .lock()
            .unwrap()
            .push((ctx.job.id.clone(), ctx.slot.name.clone()));
        self.envs
            .lock()
            .unwrap()
            .insert(ctx.job.id.clone(), runner::slot_env(ctx.slot));
        Ok(Started {
            pid: Some(1),
            ..Started::default()
        })
    }
    fn probe(&self, job: &Job) -> Probe {
        match self.done.lock().unwrap().get(&job.id) {
            Some(code) => Probe::Exited(ExitRecord {
                version: 1,
                exit_code: Some(*code),
                reason: self.exit_reasons.lock().unwrap().get(&job.id).cloned(),
                ..Default::default()
            }),
            None => Probe::Running {
                waiting_for_lock: false,
                pid: None,
            },
        }
    }
    fn stop(&self, job: &Job, attempt: u32) -> Result<(), StopError> {
        self.stop_calls
            .lock()
            .unwrap()
            .push((job.id.clone(), attempt));
        if job.pid.is_none() {
            return Err(StopError::Failed(
                "job has no recorded pid (it may still be starting)".into(),
            ));
        }
        if self
            .stop_errors
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(StopError::Failed("the host said no".into()));
        }
        self.stopped.lock().unwrap().push(job.id.clone());
        self.done.lock().unwrap().insert(job.id.clone(), 143);
        Ok(())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    jobs: BuildJobs,
    clock: Arc<AtomicI64>,
    disk: Arc<FakeDisk>,
    wake: Arc<RecordingWake>,
    exec: Arc<FakeExecutor>,
}

fn desktop(max_runners: usize) -> HostProfile {
    let mut profile = HostProfile::desktop("fakehost");
    profile.max_runners = max_runners;
    profile
}

impl Fixture {
    fn new(profile: HostProfile) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let exec = Arc::new(FakeExecutor::default());
        let (jobs, clock, disk, wake) = Self::build(
            dir.path(),
            profile,
            Some(exec.clone() as Arc<dyn Executor>),
            None,
        );
        Self {
            _dir: dir,
            jobs,
            clock,
            disk,
            wake,
            exec,
        }
    }

    fn build(
        root: &Path,
        profile: HostProfile,
        executor: Option<Arc<dyn Executor>>,
        clock: Option<Arc<AtomicI64>>,
    ) -> (BuildJobs, Arc<AtomicI64>, Arc<FakeDisk>, Arc<RecordingWake>) {
        let clock = clock.unwrap_or_else(|| Arc::new(AtomicI64::new(1_000_000)));
        let disk = Arc::new(FakeDisk(Mutex::new(500.0)));
        let wake = Arc::new(RecordingWake::default());
        let host = profile.id.clone();
        let cfg = BuildJobsConfig::new(root.to_path_buf(), vec![profile]);
        let tick_clock = clock.clone();
        let mut builder = BuildJobs::builder(cfg)
            .disk(disk.clone())
            .wake(wake.clone())
            .clock(move || tick_clock.load(Ordering::SeqCst));
        if let Some(executor) = executor {
            builder = builder.executor(&host, executor);
        }
        (builder.open().unwrap(), clock, disk, wake)
    }

    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn running(&self) -> Vec<Job> {
        self.jobs
            .list(&ListFilter {
                active_only: true,
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .filter(|job| job.state == JobState::Running)
            .collect()
    }
}

fn job(chat: &str, tree: &str, key: &str) -> NewJob {
    NewJob {
        op_id: format!("{chat}:{tree}:{key}"),
        chat_id: chat.into(),
        space_id: "space".into(),
        device_id: "device".into(),
        worktree_key: tree.into(),
        cwd: format!("/wt/{tree}"),
        head_sha: Some("abc123".into()),
        argv: ["cargo", "nextest", "run", key].map(String::from).to_vec(),
        wake: true,
        ..Default::default()
    }
}

// Slots, fairness, coalescing -------------------------------------------------------------------

#[test]
fn three_slots_run_independently_and_no_slot_has_two_owners() {
    let fx = Fixture::new(desktop(3));
    for n in 0..5 {
        fx.jobs
            .enqueue(job(&format!("chat{n}"), &format!("tree{n}"), "t"))
            .unwrap();
    }
    fx.jobs.tick();
    let started = fx.exec.started.lock().unwrap().clone();
    assert_eq!(started.len(), 3, "max_runners = 3");
    let mut slots: Vec<_> = started.iter().map(|(_, slot)| slot.clone()).collect();
    slots.sort();
    assert_eq!(slots, ["a", "b", "c"]);
    // The database refuses a second running owner for a taken slot.
    let queued = fx
        .jobs
        .list(&ListFilter {
            active_only: true,
            ..Default::default()
        })
        .unwrap();
    let waiting = queued
        .iter()
        .find(|job| job.state == JobState::Queued)
        .unwrap();
    assert!(
        !fx.jobs
            .inner
            .store
            .claim_running(&waiting.id, "b", "mastbj-x", 1)
            .unwrap()
    );
    // Worker jobs fill the worker slots first; slot a only after.
    let envs = fx.exec.envs.lock().unwrap();
    let on = |slot: &str| {
        let id = &started.iter().find(|(_, s)| s == slot).unwrap().0;
        envs[id].clone()
    };
    assert!(on("a").contains(&("CARGO_INCREMENTAL".into(), "1".into())));
    assert!(on("b").contains(&("CARGO_INCREMENTAL".into(), "0".into())));
    assert!(on("c").contains(&("CARGO_TARGET_DIR".into(), "Work/mast-target-c".into())));
}

#[test]
fn integration_job_runs_only_on_slot_a_and_workers_do_not_take_it_meanwhile() {
    let fx = Fixture::new(desktop(3));
    fx.jobs.enqueue(job("c1", "t1", "t")).unwrap();
    fx.jobs.enqueue(job("c2", "t2", "t")).unwrap();
    fx.jobs.tick();
    let mut integration = job("lead", "int", "t");
    integration.integration = true;
    let i = fx.jobs.enqueue(integration).unwrap().job;
    let w3 = fx.jobs.enqueue(job("c3", "t3", "t")).unwrap().job;
    fx.jobs.tick();
    let slot_of = |id: &str| {
        fx.exec
            .started
            .lock()
            .unwrap()
            .iter()
            .find(|(j, _)| j == id)
            .map(|(_, s)| s.clone())
    };
    assert_eq!(
        slot_of(&i.id).as_deref(),
        Some("a"),
        "integration runs on the incremental slot"
    );
    assert_eq!(
        slot_of(&w3.id),
        None,
        "no free worker slot, and a is taken by the integration job"
    );
    assert_eq!(fx.jobs.hold("desktop"), Some(Hold::RunnerCap));
}

#[test]
fn round_robin_across_worktrees_with_fifo_inside_one() {
    let fx = Fixture::new(desktop(1));
    let mut ids = Vec::new();
    for (chat, tree, key) in [
        ("a", "A", "1"),
        ("a2", "A", "2"),
        ("a3", "A", "3"),
        ("b", "B", "1"),
        ("c", "C", "1"),
    ] {
        ids.push((
            format!("{tree}{key}"),
            fx.jobs.enqueue(job(chat, tree, key)).unwrap().job.id,
        ));
    }
    let label = |id: &str| ids.iter().find(|(_, j)| j == id).unwrap().0.clone();
    for _ in 0..5 {
        fx.jobs.tick();
        let running = fx.running();
        assert_eq!(running.len(), 1);
        fx.exec.finish(&running[0].id, 0);
    }
    fx.jobs.tick();
    let order: Vec<String> = fx.exec.started_ids().iter().map(|id| label(id)).collect();
    // Oldest head first, except the worktree that just ran: A2 (queued 2nd) beats C1 (5th) once B1 ran.
    assert_eq!(order, ["A1", "B1", "A2", "C1", "A3"]);
}

#[test]
fn identical_queued_jobs_coalesce_and_wake_every_waiter() {
    let fx = Fixture::new(desktop(1));
    // Occupy the only runner so the twins stay queued.
    fx.jobs.enqueue(job("busy", "other", "x")).unwrap();
    fx.jobs.tick();
    let first = fx.jobs.enqueue(job("chat-1", "tree", "t")).unwrap();
    let second = fx.jobs.enqueue(job("chat-2", "tree", "t")).unwrap();
    assert!(!first.coalesced && second.coalesced);
    assert_eq!(first.job.id, second.job.id);
    assert_eq!(fx.jobs.active_job_count("chat-2"), 1);
    let blocker = fx.running()[0].id.clone();
    fx.exec.finish(&blocker, 0);
    fx.jobs.tick();
    // The twin is running now: an identical job is new work, because the tree may have changed.
    let third = fx.jobs.enqueue(job("chat-3", "tree", "t")).unwrap();
    assert!(!third.coalesced && third.job.id != first.job.id);
    fx.exec.finish(&first.job.id, 1);
    fx.jobs.tick();
    fx.advance(10_000);
    fx.jobs.tick();
    let chats: Vec<String> = fx
        .wake
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|(c, ..)| c.clone())
        .collect();
    assert!(chats.contains(&"chat-1".to_string()) && chats.contains(&"chat-2".to_string()));
}

#[test]
fn idempotency_key_replays_and_conflicts() {
    let fx = Fixture::new(desktop(1));
    let first = fx.jobs.enqueue(job("chat", "tree", "t")).unwrap();
    let replay = fx.jobs.enqueue(job("chat", "tree", "t")).unwrap();
    assert!(replay.replay);
    assert_eq!(first.job.id, replay.job.id);
    let mut other = job("chat", "tree", "t");
    other.argv.push("--release".into());
    assert!(matches!(
        fx.jobs.enqueue(other),
        Err(BuildJobError::OperationConflict(_))
    ));
}

#[test]
fn per_chat_limit_and_slot_env_are_enforced_at_enqueue() {
    let fx = Fixture::new(desktop(1));
    for n in 0..4 {
        fx.jobs.enqueue(job("chat", &format!("t{n}"), "t")).unwrap();
    }
    assert!(matches!(
        fx.jobs.enqueue(job("chat", "t9", "t")),
        Err(BuildJobError::Limit(_))
    ));
    let mut env = job("other", "t", "t");
    env.env.insert("CARGO_TARGET_DIR".into(), "/x".into());
    assert!(matches!(
        fx.jobs.enqueue(env),
        Err(BuildJobError::Invalid(_))
    ));
    let mut no_sha = job("other", "t", "t");
    no_sha.head_sha = None;
    assert!(matches!(
        fx.jobs.enqueue(no_sha),
        Err(BuildJobError::Invalid(_))
    ));
}

#[test]
fn awaiting_approval_does_not_run_until_approved() {
    let fx = Fixture::new(desktop(3));
    let mut pending = job("chat", "tree", "t");
    pending.awaiting_approval = true;
    let queued = fx.jobs.enqueue(pending).unwrap().job;
    fx.jobs.tick();
    assert!(fx.exec.started_ids().is_empty());
    assert_eq!(
        fx.jobs.active_job_count("chat"),
        1,
        "awaiting approval counts as active"
    );
    fx.jobs.approve(&queued.id).unwrap();
    fx.jobs.tick();
    assert_eq!(fx.exec.started_ids(), [queued.id]);
}

// Disk gates ------------------------------------------------------------------------------------

#[test]
fn disk_gates_50_start_30_override_15_hold_12_abort() {
    let fx = Fixture::new(desktop(3));
    *fx.disk.0.lock().unwrap() = 40.0;
    let plain = fx.jobs.enqueue(job("a", "A", "t")).unwrap().job;
    let mut project = job("b", "B", "t");
    project.start_free_gib = Some(30);
    let project = fx.jobs.enqueue(project).unwrap().job;
    fx.jobs.tick();
    // 40 GiB free: below the default 50, above the project override 30.
    assert_eq!(fx.exec.started_ids(), [project.id.clone()]);
    assert!(matches!(
        fx.jobs.hold("desktop"),
        Some(Hold::DiskBelowStart { need_gib: 50, .. })
    ));
    // Below the 15 GiB hold nothing starts, override or not.
    *fx.disk.0.lock().unwrap() = 14.0;
    let mut another = job("c", "C", "t");
    another.start_free_gib = Some(10);
    fx.jobs.enqueue(another).unwrap();
    fx.jobs.tick();
    assert_eq!(fx.exec.started_ids().len(), 1);
    assert!(matches!(
        fx.jobs.hold("desktop"),
        Some(Hold::DiskBelowHold { .. })
    ));
    // 12.5 GiB: the running job is kept; 11.5 GiB: its own process group is stopped.
    *fx.disk.0.lock().unwrap() = 12.5;
    fx.jobs.tick();
    assert!(fx.exec.stopped.lock().unwrap().is_empty());
    *fx.disk.0.lock().unwrap() = 11.5;
    fx.jobs.tick();
    assert_eq!(*fx.exec.stopped.lock().unwrap(), [project.id.clone()]);
    fx.jobs.tick();
    let ended = fx.jobs.get(&project.id).unwrap();
    assert_eq!(ended.state, JobState::Failed);
    assert!(ended.reason.unwrap().contains("abort gate"));
    // Back above 50 GiB the held job starts.
    *fx.disk.0.lock().unwrap() = 60.0;
    fx.jobs.tick();
    assert!(fx.exec.started_ids().contains(&plain.id));
}

// Quiet-window lease ----------------------------------------------------------------------------

#[test]
fn quiet_window_drains_holds_queued_jobs_and_releases() {
    let fx = Fixture::new(desktop(3));
    let running = fx.jobs.enqueue(job("a", "A", "t")).unwrap().job;
    fx.jobs.tick();
    let lease = fx.jobs.acquire_quiet_window("desktop", "bench").unwrap();
    assert!(!lease.granted);
    assert!(
        fx.jobs
            .acquire_quiet_window("desktop", "someone-else")
            .is_err()
    );
    let held = fx.jobs.enqueue(job("b", "B", "t")).unwrap().job;
    fx.jobs.tick();
    assert_eq!(
        fx.exec.started_ids(),
        [running.id.clone()],
        "queued jobs hold during the drain"
    );
    assert!(!fx.jobs.quiet_window("desktop").unwrap().unwrap().granted);
    // The running job finishes; the next tick grants the lease with the host empty.
    fx.exec.finish(&running.id, 0);
    fx.jobs.tick();
    assert!(fx.jobs.quiet_window("desktop").unwrap().unwrap().granted);
    assert_eq!(
        fx.exec.started_ids().len(),
        1,
        "still held while the benchmark runs"
    );
    assert_eq!(fx.jobs.hold("desktop"), Some(Hold::QuietWindow));
    // A job that carries the lease runs inside it; the rest keep waiting.
    let mut timing = job("bench", "T", "timing");
    timing.lease_id = Some(lease.lease_id.clone());
    let timing = fx.jobs.enqueue(timing).unwrap().job;
    fx.jobs.tick();
    assert_eq!(
        fx.exec.started_ids(),
        [running.id.clone(), timing.id.clone()]
    );
    // Release lets the held job go.
    assert!(
        fx.jobs
            .release_quiet_window("desktop", &lease.lease_id)
            .unwrap()
    );
    fx.jobs.tick();
    assert!(fx.exec.started_ids().contains(&held.id));
}

#[test]
fn quiet_window_lapses_after_its_ttl() {
    let fx = Fixture::new(desktop(3));
    fx.jobs.acquire_quiet_window("desktop", "bench").unwrap();
    let queued = fx.jobs.enqueue(job("a", "A", "t")).unwrap().job;
    fx.jobs.tick();
    assert!(fx.exec.started_ids().is_empty());
    fx.advance(fx.jobs.config().quiet_window_ttl_ms + 1);
    fx.jobs.tick();
    assert_eq!(fx.exec.started_ids(), [queued.id]);
}

#[test]
fn start_refused_as_busy_puts_the_job_back_in_the_queue() {
    let fx = Fixture::new(desktop(3));
    fx.exec.busy.store(true, Ordering::SeqCst);
    let queued = fx.jobs.enqueue(job("a", "A", "t")).unwrap().job;
    fx.jobs.tick();
    let after = fx.jobs.get(&queued.id).unwrap();
    assert_eq!(after.state, JobState::Queued);
    assert_eq!(after.reason.as_deref(), Some("slot busy"));
    assert_eq!(fx.jobs.position(&queued.id).unwrap(), 1);
    fx.exec.busy.store(false, Ordering::SeqCst);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Running);
}

#[test]
fn cancel_queued_and_running_and_chat_ownership() {
    let fx = Fixture::new(desktop(1));
    let running = fx.jobs.enqueue(job("owner", "A", "1")).unwrap().job;
    let queued = fx.jobs.enqueue(job("owner", "B", "2")).unwrap().job;
    fx.jobs.tick();
    assert!(fx.jobs.cancel(&queued.id, Some("intruder")).is_err());
    assert_eq!(
        fx.jobs.cancel(&queued.id, Some("owner")).unwrap().state,
        JobState::Cancelled
    );
    fx.jobs.cancel(&running.id, None).unwrap();
    assert_eq!(*fx.exec.stopped.lock().unwrap(), [running.id.clone()]);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&running.id).unwrap().state, JobState::Cancelled);
    assert_eq!(fx.jobs.active_job_count("owner"), 0);
}

// Archive ---------------------------------------------------------------------------------------

#[test]
fn archiving_the_owner_cancels_its_queued_job_once_and_replay_changes_nothing() {
    let fx = Fixture::new(desktop(1));
    fx.jobs.enqueue(job("busy", "other", "x")).unwrap();
    fx.jobs.tick();
    let queued = fx.jobs.enqueue(job("owner", "B", "2")).unwrap().job;
    assert_eq!(fx.jobs.cancel_for_archived_chat("owner"), 1);
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Cancelled);
    assert_eq!(fx.jobs.cancel_for_archived_chat("owner"), 0);
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Cancelled);
    assert_eq!(fx.jobs.cancel_for_archived_chat("never-seen"), 0);
}

#[test]
fn archiving_one_waiter_of_a_shared_job_only_detaches_it() {
    let fx = Fixture::new(desktop(1));
    fx.jobs.enqueue(job("busy", "other", "x")).unwrap();
    fx.jobs.tick();
    let first = fx.jobs.enqueue(job("chat-1", "tree", "t")).unwrap();
    let second = fx.jobs.enqueue(job("chat-2", "tree", "t")).unwrap();
    assert_eq!(first.job.id, second.job.id);
    fx.jobs.cancel_for_archived_chat("chat-2");
    assert_eq!(fx.jobs.get(&first.job.id).unwrap().state, JobState::Queued);
    assert_eq!(fx.jobs.active_job_count("chat-2"), 0);
    assert_eq!(fx.jobs.active_job_count("chat-1"), 1);
}

#[test]
fn archiving_the_owner_of_a_shared_job_detaches_it_and_the_last_waiter_cancels() {
    let fx = Fixture::new(desktop(1));
    fx.jobs.enqueue(job("busy", "other", "x")).unwrap();
    fx.jobs.tick();
    let first = fx.jobs.enqueue(job("owner", "tree", "t")).unwrap();
    let second = fx.jobs.enqueue(job("chat-2", "tree", "t")).unwrap();
    assert_eq!(first.job.id, second.job.id);
    assert_eq!(fx.jobs.cancel_for_archived_chat("owner"), 1);
    assert_eq!(fx.jobs.get(&first.job.id).unwrap().state, JobState::Queued);
    assert_eq!(fx.jobs.active_job_count("owner"), 0);
    assert_eq!(fx.jobs.active_job_count("chat-2"), 1);
    // A replay finds nothing; the last waiter leaving cancels the job.
    assert_eq!(fx.jobs.cancel_for_archived_chat("owner"), 0);
    assert_eq!(fx.jobs.get(&first.job.id).unwrap().state, JobState::Queued);
    assert_eq!(fx.jobs.cancel_for_archived_chat("chat-2"), 1);
    assert_eq!(fx.jobs.get(&first.job.id).unwrap().state, JobState::Cancelled);
}

#[test]
fn archiving_the_owner_stops_a_running_job_and_the_sweep_finds_archived_owners() {
    let fx = Fixture::new(desktop(2));
    let running = fx.jobs.enqueue(job("owner", "A", "1")).unwrap().job;
    fx.jobs.tick();
    let kept = fx.jobs.enqueue(job("live", "B", "2")).unwrap().job;
    assert_eq!(fx.jobs.cancel_for_archived_owners(&|chat| chat == "owner"), 1);
    assert_eq!(*fx.exec.stopped.lock().unwrap(), [running.id.clone()]);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&running.id).unwrap().state, JobState::Cancelled);
    assert_ne!(fx.jobs.get(&kept.id).unwrap().state, JobState::Cancelled);
}

// Wakes -----------------------------------------------------------------------------------------

#[test]
fn completions_within_ten_seconds_batch_into_one_wake_under_2kb() {
    let fx = Fixture::new(desktop(3));
    let first = fx.jobs.enqueue(job("chat", "A", "1")).unwrap().job;
    let second = fx.jobs.enqueue(job("chat", "B", "2")).unwrap().job;
    fx.jobs.tick();
    for id in [&first.id, &second.id] {
        std::fs::write(
            &fx.jobs.get(id).unwrap().log_path,
            "error[E0308]: mismatched types\n".repeat(80),
        )
        .unwrap();
        fx.exec.finish(id, 101);
    }
    fx.jobs.tick();
    fx.advance(9_000);
    fx.jobs.tick();
    assert!(
        fx.wake.sent.lock().unwrap().is_empty(),
        "the window is still open"
    );
    fx.advance(1_000);
    fx.jobs.tick();
    fx.jobs.tick();
    let sent = fx.wake.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "one message, delivered once");
    let (chat, text, _) = &sent[0];
    assert_eq!(chat, "chat");
    assert!(text.len() <= WAKE_MAX_BYTES, "{} bytes", text.len());
    assert!(text.contains(&first.id) && text.contains(&second.id) && text.contains("failed"));
    assert!(text.ends_with("Use build_log { jobId } for the full log."));
}

#[test]
fn a_failed_delivery_stays_pending_and_is_retried() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "1")).unwrap().job;
    fx.jobs.tick();
    fx.exec.finish(&queued.id, 0);
    fx.jobs.tick();
    fx.advance(10_000);
    fx.wake.fail.store(true, Ordering::SeqCst);
    fx.jobs.tick();
    assert!(fx.wake.sent.lock().unwrap().is_empty());
    fx.wake.fail.store(false, Ordering::SeqCst);
    fx.advance(1_000); // the first retry waits 1 s
    fx.jobs.tick();
    assert_eq!(fx.wake.sent.lock().unwrap().len(), 1);
}

#[test]
fn wake_is_not_requested_when_wake_is_false() {
    let fx = Fixture::new(desktop(3));
    let mut quiet = job("chat", "A", "1");
    quiet.wake = false;
    let queued = fx.jobs.enqueue(quiet).unwrap().job;
    fx.jobs.tick();
    fx.exec.finish(&queued.id, 0);
    fx.jobs.tick();
    fx.advance(60_000);
    fx.jobs.tick();
    assert!(fx.wake.sent.lock().unwrap().is_empty());
}

// Scheduler (pure) ------------------------------------------------------------------------------

#[test]
fn plan_keeps_the_integration_slot_for_integration_jobs() {
    let profile = desktop(3);
    let cand = |id: &str, tree: &str, integration: bool, seq: i64| Candidate {
        id: id.into(),
        seq,
        worktree_key: tree.into(),
        integration,
        start_free_gib: None,
        lease_id: None,
    };
    let candidates = [
        cand("w1", "A", false, 1),
        cand("w2", "B", false, 2),
        cand("w3", "C", false, 3),
        cand("i1", "D", true, 4),
    ];
    let plan = plan_starts(&profile, &candidates, &[], None, Ok(100.0), None);
    assert_eq!(
        plan.starts,
        [
            ("w1".into(), "b".into()),
            ("w2".into(), "c".into()),
            ("i1".into(), "a".into())
        ]
    );
    // w3 has no free worker slot and a is taken by the integration job; it waits at the runner cap.
    assert_eq!(plan.held, Some(Hold::RunnerCap));
}

#[test]
fn plan_holds_without_disk_information() {
    let candidate = Candidate {
        id: "j".into(),
        seq: 1,
        worktree_key: "A".into(),
        integration: false,
        start_free_gib: None,
        lease_id: None,
    };
    let plan = plan_starts(
        &desktop(3),
        &[candidate],
        &[],
        None,
        Err("ssh down".into()),
        None,
    );
    assert!(plan.starts.is_empty());
    assert_eq!(plan.held, Some(Hold::DiskUnknown("ssh down".into())));
}

// Real supervisor, restart recovery -------------------------------------------------------------

fn local_fixture() -> (tempfile::TempDir, BuildJobs, Arc<AtomicI64>) {
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().to_path_buf();
    let (jobs, clock, ..) = Fixture::build(dir.path(), HostProfile::local(probe), None, None);
    (dir, jobs, clock)
}

fn local_job(chat: &str, script: &str) -> NewJob {
    NewJob {
        op_id: format!("{chat}:{script}"),
        chat_id: chat.into(),
        space_id: "space".into(),
        device_id: "device".into(),
        worktree_key: chat.into(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        argv: vec!["sh".into(), "-c".into(), script.into()],
        wake: true,
        ..Default::default()
    }
}

#[test]
fn log_slice_is_positional_and_wakes_require_a_waiter() {
    let (_dir, jobs, _) = local_fixture();
    let job = jobs.enqueue(local_job("owner", "fixture")).unwrap().job;
    std::fs::write(&job.log_path, b"0123456789").unwrap();
    assert_eq!(jobs.log_slice(&job, 3, 4).unwrap(), ("3456".into(), 7));
    assert!(jobs.arm_wake(&job.id, "other").is_err());
    assert!(jobs.arm_wake(&job.id, "owner").is_ok());
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn wait_for_state(jobs: &BuildJobs, id: &str, state: JobState) -> Job {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        jobs.tick();
        let job = jobs.get(id).unwrap();
        if job.state == state {
            return job;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {}: job is {} ({:?}, exit {:?})",
            state.as_str(),
            job.state.as_str(),
            job.reason,
            job.exit_code
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn local_supervisor_runs_the_command_logs_and_reports_the_exit_code() {
    let (_dir, jobs, _) = local_fixture();
    let queued = jobs
        .enqueue(local_job("c", "echo hello-from-job; echo oops >&2; exit 3"))
        .unwrap()
        .job;
    let done = wait_for_state(&jobs, &queued.id, JobState::Failed);
    assert_eq!(done.exit_code, Some(3));
    let log = std::fs::read_to_string(&done.log_path).unwrap();
    assert!(
        log.contains("hello-from-job") && log.contains("oops"),
        "{log}"
    );
    assert!(done.pid.is_some() && done.proc_start_time.is_some());
    let exit_file = jobs.config().jobs_dir().join(format!("{}.exit", done.id));
    assert!(exit_file.exists(), "the supervisor leaves the exit record");
}

#[test]
fn local_job_cancel_terminates_the_command_group() {
    let (_dir, jobs, _) = local_fixture();
    let queued = jobs.enqueue(local_job("c", "sleep 60")).unwrap().job;
    wait_until("running", || {
        jobs.tick();
        jobs.get(&queued.id).unwrap().state == JobState::Running
    });
    jobs.cancel(&queued.id, None).unwrap();
    wait_for_state(&jobs, &queued.id, JobState::Cancelled);
}

#[test]
fn local_job_timeout_ends_timed_out() {
    let (_dir, jobs, _) = local_fixture();
    let mut slow = local_job("c", "sleep 60");
    slow.timeout_secs = Some(1);
    let queued = jobs.enqueue(slow).unwrap().job;
    let done = wait_for_state(&jobs, &queued.id, JobState::TimedOut);
    assert!(done.reason.unwrap().contains("timed out"));
}

#[test]
fn engine_restart_readopts_a_live_supervisor_and_finishes_from_its_exit_file() {
    let (dir, jobs, clock) = local_fixture();
    let queued = jobs
        .enqueue(local_job("c", "sleep 2; echo survived"))
        .unwrap()
        .job;
    wait_until("running", || {
        jobs.tick();
        jobs.get(&queued.id).unwrap().state == JobState::Running
    });
    drop(jobs); // the engine goes away; the detached supervisor keeps going
    let (restarted, ..) = Fixture::build(
        dir.path(),
        HostProfile::local(dir.path().to_path_buf()),
        None,
        Some(clock),
    );
    let recovered = restarted.recover().unwrap();
    assert_eq!(recovered.adopted, [queued.id.clone()], "{recovered:?}");
    let done = wait_for_state(&restarted, &queued.id, JobState::Succeeded);
    assert!(
        std::fs::read_to_string(&done.log_path)
            .unwrap()
            .contains("survived")
    );
}

#[test]
fn restart_finishes_a_job_whose_exit_file_arrived_while_the_engine_was_down() {
    let (dir, jobs, clock) = local_fixture();
    let queued = jobs.enqueue(local_job("c", "exit 0")).unwrap().job;
    wait_until("running", || {
        jobs.tick();
        jobs.get(&queued.id).unwrap().state == JobState::Running
    });
    let exit_file = jobs.config().jobs_dir().join(format!("{}.exit", queued.id));
    wait_until("exit file", || exit_file.exists());
    drop(jobs);
    let (restarted, ..) = Fixture::build(
        dir.path(),
        HostProfile::local(dir.path().to_path_buf()),
        None,
        Some(clock),
    );
    let recovered = restarted.recover().unwrap();
    assert_eq!(recovered.finished, [queued.id.clone()]);
    assert_eq!(
        restarted.get(&queued.id).unwrap().state,
        JobState::Succeeded
    );
}

#[test]
fn restart_marks_a_reused_pid_lost_and_never_signals_it() {
    let (dir, jobs, clock) = local_fixture();
    let queued = jobs.enqueue(local_job("c", "sleep 60")).unwrap().job;
    // Pretend the supervisor was this very (live) test process, recorded with another start time.
    let own = std::process::id() as i64;
    assert!(
        jobs.inner
            .store
            .claim_running(&queued.id, "local", "mastbj-x", 1)
            .unwrap()
    );
    jobs.inner
        .store
        .record_started(
            &queued.id,
            &Started {
                pid: Some(own),
                pgid: Some(own),
                proc_start_time: Some("1".into()),
                remote_name: None,
            },
        )
        .unwrap();
    drop(jobs);
    let (restarted, ..) = Fixture::build(
        dir.path(),
        HostProfile::local(dir.path().to_path_buf()),
        None,
        Some(clock),
    );
    let recovered = restarted.recover().unwrap();
    assert_eq!(recovered.lost, [queued.id.clone()]);
    let lost = restarted.get(&queued.id).unwrap();
    assert_eq!(lost.state, JobState::Lost);
    assert!(lost.reason.clone().unwrap().contains("reused"));
    // stop() refuses a pid whose start time does not match, so the process was never signalled.
    let executor = LocalExecutor::new(
        restarted.config().jobs_dir(),
        SupervisorCommand::current_exe(),
    );
    let mut stale = lost.clone();
    stale.proc_start_time = Some("1".into());
    assert!(executor.stop(&stale, 0).is_err());
}

#[test]
fn restart_marks_a_supervisor_that_died_without_an_exit_record_lost() {
    let (dir, jobs, clock) = local_fixture();
    let queued = jobs.enqueue(local_job("c", "sleep 60")).unwrap().job;
    wait_until("running", || {
        jobs.tick();
        jobs.get(&queued.id).unwrap().state == JobState::Running
    });
    let running = jobs.get(&queued.id).unwrap();
    let child_file = jobs
        .config()
        .jobs_dir()
        .join(format!("{}.child", queued.id));
    wait_until("child file", || child_file.exists());
    let child: i32 = std::fs::read_to_string(&child_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: kills the test's own supervisor and its command group.
    unsafe {
        libc::kill(running.pid.unwrap() as i32, libc::SIGKILL);
        libc::kill(-child, libc::SIGKILL);
    }
    wait_until("supervisor gone", || {
        runner::proc_start_time(running.pid.unwrap()).is_none()
    });
    drop(jobs);
    let (restarted, ..) = Fixture::build(
        dir.path(),
        HostProfile::local(dir.path().to_path_buf()),
        None,
        Some(clock),
    );
    let recovered = restarted.recover().unwrap();
    assert_eq!(recovered.lost, [queued.id.clone()]);
    assert!(
        restarted
            .get(&queued.id)
            .unwrap()
            .reason
            .unwrap()
            .contains("without an exit record")
    );
}

#[test]
fn an_exit_record_of_an_unknown_version_reads_as_lost() {
    let (dir, jobs, clock) = local_fixture();
    let queued = jobs.enqueue(local_job("c", "sleep 60")).unwrap().job;
    assert!(
        jobs.inner
            .store
            .claim_running(&queued.id, "local", "mastbj-x", 1)
            .unwrap()
    );
    std::fs::write(
        jobs.config().jobs_dir().join(format!("{}.exit", queued.id)),
        r#"{"version":99,"exitCode":0}"#,
    )
    .unwrap();
    drop(jobs);
    let (restarted, ..) = Fixture::build(
        dir.path(),
        HostProfile::local(dir.path().to_path_buf()),
        None,
        Some(clock),
    );
    restarted.recover().unwrap();
    let lost = restarted.get(&queued.id).unwrap();
    assert_eq!(lost.state, JobState::Lost);
    assert!(lost.reason.unwrap().contains("unknown version"));
}

#[test]
fn a_newer_database_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path()).unwrap());
    let c = rusqlite::Connection::open(dir.path().join("build-jobs.sqlite3")).unwrap();
    c.pragma_update(None, "user_version", 99).unwrap();
    drop(c);
    assert!(Store::open(dir.path()).is_err());
}

// Remote executor: adapter over scripts/remote-cargo.sh -------------------------------------------

#[derive(Default)]
struct FakeTransport {
    cargo_calls: Mutex<Vec<Vec<String>>>,
    ssh_calls: Mutex<Vec<(String, Vec<String>)>>,
    /// Replies keyed by the first argument of a remote-cargo call (`start`, `status`, ...).
    replies: Mutex<HashMap<String, (i32, String)>>,
    /// The script cannot be run on this machine (a local error, not an ssh failure).
    cargo_error: Mutex<Option<String>>,
    /// What reading a job's pid file on the host prints.
    pid_reply: Mutex<Option<String>>,
}
impl FakeTransport {
    fn reply(&self, verb: &str, code: i32, stdout: &str) {
        self.replies
            .lock()
            .unwrap()
            .insert(verb.into(), (code, stdout.into()));
    }
}
impl RemoteTransport for FakeTransport {
    fn remote_cargo(&self, args: &[String]) -> Result<ScriptOutput, String> {
        self.cargo_calls.lock().unwrap().push(args.to_vec());
        if let Some(error) = self.cargo_error.lock().unwrap().clone() {
            return Err(error);
        }
        let (code, stdout) = self
            .replies
            .lock()
            .unwrap()
            .get(&args[0])
            .cloned()
            .unwrap_or((0, String::new()));
        Ok(ScriptOutput {
            code,
            stdout,
            stderr: String::new(),
        })
    }
    fn ssh_sh(&self, ssh: &str, script: &str, args: &[String]) -> Result<ScriptOutput, String> {
        self.ssh_calls
            .lock()
            .unwrap()
            .push((ssh.into(), args.to_vec()));
        if script.contains("/tmp/$1.pid") && self.pid_reply.lock().unwrap().is_some() {
            let stdout = self.pid_reply.lock().unwrap().clone().unwrap();
            return Ok(ScriptOutput {
                code: 0,
                stdout,
                stderr: String::new(),
            });
        }
        Ok(ScriptOutput {
            code: 0,
            stdout: "log tail\nerror: boom\n".into(),
            stderr: String::new(),
        })
    }
}

fn remote_fixture(
    profile: HostProfile,
) -> (
    tempfile::TempDir,
    BuildJobs,
    Arc<FakeTransport>,
    Arc<AtomicI64>,
) {
    let dir = tempfile::tempdir().unwrap();
    let transport = Arc::new(FakeTransport::default());
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let tick_clock = clock.clone();
    let cfg = BuildJobsConfig::new(dir.path().to_path_buf(), vec![profile]);
    let jobs = BuildJobs::builder(cfg)
        .transport(transport.clone())
        .disk(Arc::new(FakeDisk(Mutex::new(500.0))))
        .wake(Arc::new(RecordingWake::default()))
        .clock(move || tick_clock.load(Ordering::SeqCst))
        .open()
        .unwrap();
    (dir, jobs, transport, clock)
}

#[test]
fn slot_checkout_is_materialized_only_when_the_job_is_dequeued() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply(
        "start",
        0,
        "started mastbj-x pid 4242 slot b log /tmp/mastbj-x.log\n",
    );
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    assert!(
        transport.ssh_calls.lock().unwrap().is_empty()
            && transport.cargo_calls.lock().unwrap().is_empty(),
        "nothing is provisioned at enqueue"
    );
    jobs.tick();
    let name = jobs.get(&queued.id).unwrap().remote_name.unwrap();
    assert!(name.starts_with(&format!("mastbj-{}-", queued.id)), "{name}");
    let calls = transport.cargo_calls.lock().unwrap().clone();
    assert_eq!(
        calls[0],
        [
            "start",
            "--admit",
            "--checkout",
            "Work/mast",
            "abc123",
            "Work/mast-target-b",
            "0",
            "fakehost",
            "Work/mast-wt-build-b",
            "b",
            name.as_str(),
            "--",
            "cargo",
            "nextest",
            "run",
            "t"
        ],
        "worker slots build with CARGO_INCREMENTAL=0"
    );
    let running = jobs.get(&queued.id).unwrap();
    assert_eq!(
        (running.state, running.pid, running.slot.as_deref()),
        (JobState::Running, Some(4242), Some("b"))
    );
}

#[test]
fn integration_slot_checkout_is_incremental_and_serial_mode_passes_the_device_serial() {
    let (_dir, jobs, transport, _) =
        remote_fixture(HostProfile::desktop_serial("fakehost", "desktop-1"));
    let mut int = job("lead", "int", "t");
    int.integration = true;
    jobs.enqueue(int).unwrap();
    jobs.tick();
    let calls = transport.cargo_calls.lock().unwrap().clone();
    assert_eq!(
        calls[0][..3],
        [
            "start".to_string(),
            "--device-serial".into(),
            "desktop-1".into()
        ]
    );
    assert_eq!(calls[0][7], "1", "the integration slot is incremental");
    assert_eq!(calls[0][9], "Work/mast-wt-build-a");
}

#[test]
fn remote_probe_maps_every_script_status() {
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    transport.reply("start", 0, "started x pid 7 slot b\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    transport.reply("status", 0, "running\n");
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Running);
    // An unreachable host keeps the job running instead of failing it.
    transport.reply("status", 255, "");
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Running);
    // An unreadable job is probed again after a 30 s pause, not on every tick.
    clock.fetch_add(31_000, Ordering::SeqCst);
    transport.reply("status", 0, "exit 101\n");
    transport.reply(
        "wait",
        1,
        "exit 101\nerror: boom\ntest result: FAILED. 1 passed; 1 failed\n",
    );
    jobs.tick();
    let failed = jobs.get(&queued.id).unwrap();
    assert_eq!(
        (failed.state, failed.exit_code),
        (JobState::Failed, Some(101))
    );
    assert!(failed.summary_json.unwrap().contains("test result: FAILED"));
    assert!(
        std::fs::read_to_string(&failed.log_path)
            .unwrap()
            .contains("error: boom")
    );
}

#[test]
fn remote_wrapper_and_ambiguous_outcomes_fail_without_a_cargo_exit() {
    for (status, reason) in [
        ("infrastructure slot-env", "slot environment"),
        ("infrastructure log", "build log"),
        ("infrastructure cwd", "build directory"),
        ("infrastructure cargo-unavailable", "Cargo on PATH"),
        ("infrastructure slot-moved", "slot checkout changed mid-job"),
        ("exit 126", "exit 126 is ambiguous"),
        ("exit 127", "exit 127 is ambiguous"),
        ("infrastructure ambiguous-exit-126", "exit 126 is ambiguous"),
        ("infrastructure ambiguous-exit-127", "exit 127 is ambiguous"),
    ] {
        let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
        // Adopt a finished job after a lost start answer, including tagged fences.
        transport.reply("start", 255, "");
        transport.reply("fence", 0, status);
        transport.reply("status", 0, status);
        transport.reply("wait", 1, status);
        let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
        jobs.tick();
        assert!(jobs.get(&queued.id).unwrap().pid.is_some());
        jobs.tick();
        let failed = jobs.get(&queued.id).unwrap();
        assert_eq!((failed.state, failed.exit_code), (JobState::Failed, None));
        assert!(failed.reason.as_deref().unwrap().contains(reason), "{failed:?}");
    }
}

#[test]
fn remote_died_and_unknown_jobs_are_lost() {
    for (status, expected) in [
        ("died", "without an exit marker"),
        ("unknown", "no longer knows"),
    ] {
        let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
        // A confirmed start (the script printed a pid): the host forgetting it means lost.
        transport.reply("start", 0, "started x pid 7 slot b\n");
        let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
        jobs.tick();
        transport.reply("status", 1, status);
        jobs.tick();
        let lost = jobs.get(&queued.id).unwrap();
        assert_eq!(lost.state, JobState::Lost);
        assert!(lost.reason.unwrap().contains(expected));
    }
}

#[test]
fn remote_busy_slot_requeues_and_a_missing_commit_fails_the_job() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 1, "slot b busy: someone\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Queued);
    // A disk warning ahead of the verdict must not make the failure look transient.
    transport.reply(
        "start",
        1,
        "warning: 40 GiB projected free on /home, below the 50 GiB planning target\ncommit abc123 is not on this host; push the branch to it first\n",
    );
    jobs.tick();
    let failed = jobs.get(&queued.id).unwrap();
    assert_eq!(failed.state, JobState::Failed);
    assert!(failed.reason.unwrap().contains("not on this host"));
}

#[test]
fn only_cargo_runs_on_a_remote_host() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    let mut shell = job("chat", "A", "t");
    shell.argv = vec!["sh".into(), "-c".into(), "id".into()];
    let queued = jobs.enqueue(shell).unwrap().job;
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Failed);
    assert!(transport.cargo_calls.lock().unwrap().is_empty());
}

#[test]
fn remote_stop_goes_through_remote_cargo_stop() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    jobs.cancel(&queued.id, None).unwrap();
    let calls = transport.cargo_calls.lock().unwrap().clone();
    assert_eq!(calls.last().unwrap()[0], "stop");
}

#[test]
fn lease_jobs_start_with_quiet_window_and_admission_refusals_requeue_but_policy_refusals_fail() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    let lease = jobs.acquire_quiet_window("desktop", "bench").unwrap();
    let mut timing = job("bench", "T", "timing");
    timing.lease_id = Some(lease.lease_id.clone());
    jobs.enqueue(timing).unwrap();
    jobs.tick();
    assert_eq!(
        transport.cargo_calls.lock().unwrap()[0][..2],
        ["start", "--quiet-window"]
    );

    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    transport.reply("start", 1, "refused: 3 job(s) already run, limit 3\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Queued);
    clock.fetch_add(16_000, Ordering::SeqCst); // the host backoff after a host-level refusal
    transport.reply(
        "start",
        1,
        "refused: slot b must run in /home/x/Work/mast-wt-build-b, not y\n",
    );
    jobs.tick();
    let failed = jobs.get(&queued.id).unwrap();
    assert_eq!(failed.state, JobState::Failed);
    assert!(failed.reason.unwrap().contains("must run in"));
}

/// A throwaway build host for the real `scripts/remote-cargo.sh`: `ssh` is a shell that runs the
/// command locally, `$HOME` is a temp dir, `cargo` is a fake (it blocks while `$HOME/hold`
/// exists) and the slot name and every lock path are the test's own, so a real host's jobs are
/// never counted or blocked.
/// Run `git` in the throwaway host's repository (`$HOME/Work/mast`).
fn git_in(home: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-C"])
        .arg(home.join("Work/mast"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct RealHost {
    _dir: tempfile::TempDir,
    home: PathBuf,
    slot: String,
    sha: String,
    transport: Arc<ProcessTransport>,
    ssh: PathBuf,
    env: Vec<(String, String)>,
    jobs: BuildJobs,
}

impl RealHost {
    /// `None` only when `MAST_SKIP_REAL_SCRIPT_TEST` is set and a prerequisite is missing, with a
    /// loud message; otherwise a missing prerequisite fails the test instead of passing it.
    fn new() -> Option<Self> {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/remote-cargo.sh");
        let have = |tool: &str| {
            std::env::var_os("PATH")
                .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(tool).exists()))
        };
        let missing: Vec<&str> = ["flock", "setsid", "git"]
            .into_iter()
            .filter(|tool| !have(tool))
            .chain((!script.exists()).then_some("scripts/remote-cargo.sh"))
            .collect();
        if !missing.is_empty() {
            if std::env::var_os("MAST_SKIP_REAL_SCRIPT_TEST").is_some() {
                eprintln!("SKIPPED real remote-cargo.sh test: missing {missing:?}");
                return None;
            }
            panic!(
                "the real remote-cargo.sh tests need {missing:?}; set MAST_SKIP_REAL_SCRIPT_TEST=1 to skip them knowingly"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(home.join("Work/mast")).unwrap();
        let write_exec = |path: PathBuf, body: &str| {
            std::fs::write(&path, body).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exec(
            bin.join("ssh"),
            "#!/bin/sh\nwhile [ \"$1\" = -o ]; do shift 2; done\nshift\ncd \"$HOME\" || exit 255\n[ ! -e ssh-down ] || exit 255\nif [ -e drop-start-answer ]; then rm drop-start-answer; sh -c \"$*\" > /dev/null; exit 255; fi\nexec sh -c \"$*\"\n",
        );
        // The script refuses `--admit` below 15 GiB free on $HOME; a throwaway HOME on tmpfs has less.
        write_exec(
            bin.join("df"),
            "#!/bin/sh\necho 'Filesystem 1024-blocks Used Available Capacity Mounted on'\necho 'fake 999999999 1 999999999 1% /'\n",
        );
        write_exec(
            bin.join("cargo"),
            &format!(
                "#!/bin/sh\necho run >> {home}/cargo-runs\necho \"$CARGO_INCREMENTAL $CARGO_TARGET_DIR $*\" > {home}/cargo-ran\nwhile [ -e {home}/hold ]; do sleep 0.1; done\n",
                home = home.display()
            ),
        );
        git_in(&home, &["init", "-q"]);
        git_in(&home, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let sha = git_in(&home, &["rev-parse", "HEAD"]);
        // The script accepts only slots a-e (f, g and h are retired). The throwaway HOME, conf and
        // lock paths keep slot `e` away from a real host, and the script is run for this test alone.
        let slot = "e".to_string();
        let mut profile = HostProfile::desktop("fakehost");
        profile.slots = vec![SlotConfig {
            name: slot.clone(),
            incremental: false,
            target_dir: None,
        }];
        profile.max_runners = 1;
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        // `--admit` runs only in the configured slots.
        std::fs::write(
            home.join("Work/mast-remote-cargo.conf"),
            format!("REMOTE_CARGO_SLOTS=\"{slot}\"\nREMOTE_CARGO_MIN_MEM_KIB=1\n"),
        )
        .unwrap();
        let lock = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let env: Vec<(String, String)> = vec![
            ("HOME".into(), home.to_string_lossy().into_owned()),
            ("PATH".into(), path),
            ("REMOTE_CARGO_SLOT_PREFIX".into(), lock("slot-")),
            ("REMOTE_CARGO_QUIET_LOCK".into(), lock("quiet.lock")),
            ("REMOTE_CARGO_ADMIT_LOCK".into(), lock("admit.lock")),
            ("REMOTE_CARGO_DEVICE_LOCK".into(), lock("device.lock")),
        ];
        let transport = Arc::new(
            ProcessTransport::new(script)
                .with_ssh(bin.join("ssh"))
                .with_env(env.clone()),
        );
        let cfg = BuildJobsConfig::new(dir.path().join("store"), vec![profile]);
        std::fs::create_dir_all(&cfg.store_root).unwrap();
        let jobs = BuildJobs::builder(cfg)
            .transport(transport.clone())
            .disk(Arc::new(FakeDisk(Mutex::new(500.0))))
            .open()
            .unwrap();
        Some(Self {
            _dir: dir,
            home,
            slot,
            sha,
            transport,
            ssh: bin.join("ssh"),
            env,
            jobs,
        })
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.home, args)
    }

    /// Another queue, with a store of its own, that builds on the same host.
    fn second_owner(&self) -> BuildJobs {
        let cfg = BuildJobsConfig::new(
            self._dir.path().join("second-store"),
            self.jobs.config().hosts.clone(),
        );
        BuildJobs::builder(cfg)
            .transport(self.transport.clone())
            .disk(Arc::new(FakeDisk(Mutex::new(500.0))))
            .open()
            .unwrap()
    }

    /// Remove the host files of another queue's jobs.
    fn forget(&self, jobs: &BuildJobs) {
        for job in jobs.list(&ListFilter::default()).unwrap_or_default() {
            if let Some(name) = job.remote_name {
                for ext in ["pid", "start", "claim", "exit", "log"] {
                    let _ = std::fs::remove_file(format!("/tmp/{name}.{ext}"));
                }
            }
        }
    }

    fn checkout(&self) -> PathBuf {
        self.home.join(format!("Work/mast-wt-build-{}", self.slot))
    }

    fn checkout_head(&self) -> String {
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(self.checkout())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&head.stdout).trim().to_string()
    }

    fn job(&self) -> NewJob {
        let mut new = job("chat", "A", "t");
        new.head_sha = Some(self.sha.clone());
        new.argv = vec!["cargo".into(), "--version".into()];
        new
    }

}

impl Drop for RealHost {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.home.join("hold"));
        for job in self.jobs.list(&ListFilter::default()).unwrap_or_default() {
            if let Some(name) = job.remote_name {
                for ext in ["pid", "start", "claim", "exit", "log"] {
                    let _ = std::fs::remove_file(format!("/tmp/{name}.{ext}"));
                }
            }
        }
    }
}

#[test]
fn real_remote_cargo_script_runs_a_job_end_to_end_with_a_fake_ssh() {
    let Some(host) = RealHost::new() else { return };
    let queued = host.jobs.enqueue(host.job()).unwrap().job;
    assert!(!host.checkout().exists(), "lazy: no checkout while queued");
    let done = wait_for_state(&host.jobs, &queued.id, JobState::Succeeded);
    assert!(
        host.checkout().join(".git").exists(),
        "checkout created when the job was dequeued"
    );
    assert_eq!(host.checkout_head(), host.sha);
    let env_file =
        std::fs::read_to_string(host.home.join(format!("Work/mast-slot-{}.env", host.slot)))
            .unwrap();
    assert!(
        env_file.contains("CARGO_INCREMENTAL=0")
            && env_file.contains(&format!("Work/mast-target-{}", host.slot)),
        "{env_file}"
    );
    let ran = std::fs::read_to_string(host.home.join("cargo-ran")).unwrap();
    assert!(ran.starts_with("0 ") && ran.contains("--version"), "{ran}");
    assert_eq!(done.exit_code, Some(0));
}

#[test]
fn another_owners_job_never_moves_the_checkout_under_a_running_job() {
    let Some(host) = RealHost::new() else { return };
    std::fs::write(host.home.join("hold"), "").unwrap();
    let first = host.jobs.enqueue(host.job()).unwrap().job;
    wait_until("running", || {
        host.jobs.tick();
        host.jobs.get(&first.id).unwrap().state == JobState::Running
    });
    wait_until("cargo started", || host.home.join("cargo-ran").exists());
    host.git(&["commit", "-q", "--allow-empty", "-m", "second"]);
    let sha = host.git(&["rev-parse", "HEAD"]);
    // A second engine with its own store: it knows nothing of the first one's job.
    let other = host.second_owner();
    let mut new = host.job();
    new.head_sha = Some(sha.clone());
    let second = other.enqueue(new).unwrap().job;
    other.tick();
    let waiting = other.get(&second.id).unwrap();
    assert_eq!(waiting.state, JobState::Queued, "{waiting:?}");
    assert!(waiting.reason.unwrap().contains("busy"));
    assert_eq!(host.checkout_head(), host.sha, "the host refused to move it");
    // Once the first job ends the slot is idle and the second owner's job runs at its commit.
    std::fs::remove_file(host.home.join("hold")).unwrap();
    wait_for_state(&host.jobs, &first.id, JobState::Succeeded);
    wait_for_state(&other, &second.id, JobState::Succeeded);
    assert_eq!(host.checkout_head(), sha);
    host.forget(&other);
}

/// How many times the fake cargo ran.
fn cargo_runs(host: &RealHost) -> usize {
    std::fs::read_to_string(host.home.join("cargo-runs"))
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[test]
fn a_start_whose_command_never_arrived_is_fenced_and_runs_once_under_a_new_name() {
    let Some(host) = RealHost::new() else { return };
    let queued = host.jobs.enqueue(host.job()).unwrap().job;
    // The connection is down for the start and for the fence: nothing is learned.
    std::fs::write(host.home.join("ssh-down"), "").unwrap();
    host.jobs.tick();
    let claimed = host.jobs.get(&queued.id).unwrap();
    assert_eq!(
        (claimed.state, claimed.pid),
        (JobState::Running, None),
        "{claimed:?}"
    );
    let first_name = claimed.remote_name.unwrap();
    // The host answers again: the lost attempt is fenced off, then the job runs once.
    std::fs::remove_file(host.home.join("ssh-down")).unwrap();
    host.jobs.recover().unwrap();
    assert_eq!(host.jobs.get(&queued.id).unwrap().state, JobState::Queued);
    // The start that was "still on its way" arrives late and is refused by the host.
    let late = host
        .transport
        .remote_cargo(&[
            "start".into(),
            "fakehost".into(),
            host.home.to_string_lossy().into_owned(),
            host.slot.clone(),
            first_name.clone(),
            "--".into(),
            "cargo".into(),
            "--version".into(),
        ])
        .unwrap();
    assert!(late.stdout.contains("name in use"), "{late:?}");
    assert_eq!(cargo_runs(&host), 0);
    wait_for_state(&host.jobs, &queued.id, JobState::Succeeded);
    assert_ne!(
        host.jobs.get(&queued.id).unwrap().remote_name.unwrap(),
        first_name
    );
    assert_eq!(cargo_runs(&host), 1);
    for ext in ["claim", "pid"] {
        let _ = std::fs::remove_file(format!("/tmp/{first_name}.{ext}"));
    }
}

#[test]
fn a_start_whose_answer_was_lost_is_adopted_and_not_run_twice() {
    let Some(host) = RealHost::new() else { return };
    std::fs::write(host.home.join("hold"), "").unwrap();
    let queued = host.jobs.enqueue(host.job()).unwrap().job;
    // The start runs on the host but its answer is lost.
    std::fs::write(host.home.join("drop-start-answer"), "").unwrap();
    host.jobs.tick();
    let adopted = host.jobs.get(&queued.id).unwrap();
    assert_eq!(adopted.state, JobState::Running, "{adopted:?}");
    assert!(adopted.pid.is_some_and(|pid| pid > 0), "{adopted:?}");
    std::fs::remove_file(host.home.join("hold")).unwrap();
    wait_for_state(&host.jobs, &queued.id, JobState::Succeeded);
    assert_eq!(cargo_runs(&host), 1);
}

// Coalescing across Spaces, detaching waiters, stopping -----------------------------------------

#[test]
fn identical_builds_coalesce_only_inside_one_space() {
    let fx = Fixture::new(desktop(3));
    let first = fx.jobs.enqueue(job("chat-a", "A", "t")).unwrap();
    let mut elsewhere = job("chat-b", "A", "t");
    elsewhere.space_id = "another-space".into();
    let second = fx.jobs.enqueue(elsewhere).unwrap();
    assert!(!second.coalesced);
    assert_ne!(first.job.id, second.job.id);
    assert_eq!(second.job.chat_id, "chat-b");
    assert!(!fx.jobs.is_waiter(&first.job.id, "chat-b").unwrap());
    // The same Space still shares one job.
    let third = fx.jobs.enqueue(job("chat-c", "A", "t")).unwrap();
    assert!(third.coalesced);
    assert_eq!(third.job.id, first.job.id);
}

#[test]
fn a_waiters_cancel_detaches_and_the_owner_or_last_waiter_cancels() {
    for running in [false, true] {
        let fx = Fixture::new(desktop(3));
        let id = fx.jobs.enqueue(job("owner", "A", "t")).unwrap().job.id;
        for chat in ["second", "third"] {
            assert!(fx.jobs.enqueue(job(chat, "A", "t")).unwrap().coalesced);
        }
        if running {
            fx.jobs.tick();
        }
        let left = fx.jobs.cancel(&id, Some("second")).unwrap();
        assert!(!left.state.is_terminal() && left.stop_reason.is_none(), "{left:?}");
        assert!(!fx.jobs.is_waiter(&id, "second").unwrap());
        assert!(fx.jobs.cancel(&id, Some("second")).is_err(), "it no longer owns it");
        assert!(fx.exec.stopped.lock().unwrap().is_empty());
        // The owner leaves while another chat still waits: the job carries on for it.
        let left = fx.jobs.cancel(&id, Some("owner")).unwrap();
        assert!(!left.state.is_terminal() && left.stop_reason.is_none(), "{left:?}");
        assert!(!fx.jobs.is_waiter(&id, "owner").unwrap());
        assert!(fx.exec.stopped.lock().unwrap().is_empty());
        let ended = fx.jobs.cancel(&id, Some("third")).unwrap();
        if running {
            assert_eq!(ended.stop_reason.as_deref(), Some("cancel"), "{ended:?}");
        } else {
            assert_eq!(ended.state, JobState::Cancelled, "{ended:?}");
        }
    }
    // The last chat waiting cancels, even if it is not the owner.
    let fx = Fixture::new(desktop(3));
    let id = fx.jobs.enqueue(job("owner", "A", "t")).unwrap().job.id;
    fx.jobs.enqueue(job("second", "A", "t")).unwrap();
    fx.jobs.inner.store.remove_waiter_for_test(&id, "owner");
    assert_eq!(fx.jobs.cancel(&id, Some("second")).unwrap().state, JobState::Cancelled);
}

#[test]
fn a_stopped_queue_starts_nothing_more() {
    let fx = Fixture::new(desktop(3));
    let jobs = fx.jobs.clone();
    fx.jobs.enqueue(job("c1", "A", "t")).unwrap();
    let second = fx.jobs.enqueue(job("c2", "B", "u")).unwrap().job;
    // The engine shuts down while the first start of the pass is in flight.
    *fx.exec.on_start.lock().unwrap() = Some(Box::new(move || jobs.stop()));
    fx.jobs.tick();
    assert_eq!(fx.exec.started_ids().len(), 1);
    fx.jobs.tick();
    assert_eq!(fx.exec.started_ids().len(), 1);
    assert_eq!(fx.jobs.get(&second.id).unwrap().state, JobState::Queued);
}

// Startup profile --------------------------------------------------------------------------------

fn settings(slot: &str) -> serde_json::Value {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    serde_json::json!({"enabled": true, "checkout": checkout, "host": {
        "id": "desktop", "sshAlias": "fakehost", "repo": "Work/mast",
        "checkoutPrefix": "Work/mast-wt-build-", "targetPrefix": "Work/mast-target-",
        "maxRunners": 1, "slots": [{"name": slot, "incremental": false}], "startMode": "admit"}})
}

#[test]
fn a_build_profile_is_accepted_only_when_every_field_is_present_and_safe() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let load = |value: &serde_json::Value| {
        std::fs::write(dir.path().join(startup::SETTINGS_FILE), value.to_string()).unwrap();
        startup::load(dir.path())
    };
    assert!(matches!(
        startup::load(dir.path()),
        Err(startup::Unavailable::NotConfigured(_))
    ));
    let profile = load(&settings("a")).unwrap();
    assert!(profile.script.ends_with("scripts/remote-cargo.sh"));
    assert_eq!(
        (profile.host.id.as_str(), profile.host.max_runners),
        ("desktop", 1)
    );
    assert!(matches!(
        load(&json!({})),
        Err(startup::Unavailable::Disabled(_))
    ));
    // Every host field is required: nothing is defaulted.
    for field in [
        "id", "sshAlias", "repo", "checkoutPrefix", "targetPrefix", "maxRunners", "slots", "startMode",
    ] {
        let mut value = settings("a");
        value["host"].as_object_mut().unwrap().remove(field);
        let error = load(&value).unwrap_err().to_string();
        assert!(error.contains(field), "{field}: {error}");
    }
    for (pointer, bad, why) in [
        ("/checkout", json!("relative/path"), "absolute path"),
        ("/checkout", json!("/nonexistent"), "cannot read"),
        ("/host/sshAlias", json!("-oProxyCommand=x"), "not an alias"),
        ("/host/sshAlias", json!("user@host"), "not an alias"),
        ("/host/repo", json!("/etc"), "host.repo"),
        ("/host/repo", json!("Work/../.."), "host.repo"),
        ("/host/checkoutPrefix", json!("a b"), "host.checkoutPrefix"),
        ("/host/targetPrefix", json!("Other/target-"), "targetPrefix must be"),
        ("/host/maxRunners", json!(2), "maxRunners"),
        ("/host/maxRunners", json!(0), "maxRunners"),
        ("/host/slots", json!([]), "at least one slot"),
        (
            "/host/slots",
            json!([{"name": "a", "incremental": true}, {"name": "a", "incremental": false}]),
            "unique",
        ),
        ("/host/startMode", json!("yolo"), "unknown variant"),
        ("/host/startMode", json!({"deviceSerial": "a b"}), "plain serial"),
    ] {
        let mut value = settings("a");
        *value.pointer_mut(pointer).unwrap() = bad;
        let error = load(&value).unwrap_err().to_string();
        assert!(error.contains(why), "{pointer}: {error}");
    }
    let mut extra = settings("a");
    extra["host"]["sshHost"] = json!("x");
    assert!(load(&extra).unwrap_err().to_string().contains("unknown field"));
    // A checkout whose script predates the fenced start is refused.
    let old = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(old.path().join("scripts")).unwrap();
    std::fs::write(old.path().join("scripts/remote-cargo.sh"), "#!/bin/sh\n").unwrap();
    let mut value = settings("a");
    value["checkout"] = json!(old.path());
    assert!(load(&value).unwrap_err().to_string().contains("too old"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_configured_queue_starts_from_its_file_and_builds_through_the_checkouts_script() {
    let Some(host) = RealHost::new() else { return };
    let data = tempfile::tempdir().unwrap();
    std::fs::write(
        data.path().join(startup::SETTINGS_FILE),
        settings(&host.slot).to_string(),
    )
    .unwrap();
    let (ssh, env) = (host.ssh.clone(), host.env.clone());
    let jobs = startup::open_with(data.path(), Arc::new(RecordingWake::default()), |script| {
        ProcessTransport::new(script).with_ssh(ssh).with_env(env)
    })
    .unwrap();
    let task = jobs.serve(|_| {});
    let queued = jobs.enqueue(host.job()).unwrap().job;
    for _ in 0..300 {
        if jobs.get(&queued.id).unwrap().state.is_terminal() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    task.abort();
    let done = jobs.get(&queued.id).unwrap();
    assert_eq!(done.state, JobState::Succeeded, "{done:?}");
    assert_eq!(host.checkout_head(), host.sha);
    host.forget(&jobs);
}

// Stop retry, cancel during the start window ----------------------------------------------------

#[test]
fn a_failed_stop_is_retried_with_backoff_and_escalates_on_the_third_attempt() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    fx.jobs.tick();
    fx.exec.stop_errors.store(2, Ordering::SeqCst);
    fx.jobs.cancel(&queued.id, None).unwrap();
    let calls = |fx: &Fixture| fx.exec.stop_calls.lock().unwrap().clone();
    assert_eq!(calls(&fx), [(queued.id.clone(), 0)]);
    fx.jobs.tick();
    assert_eq!(calls(&fx).len(), 1, "not due before the 5 s backoff");
    fx.advance(5_000);
    fx.jobs.tick();
    assert_eq!(calls(&fx).len(), 2);
    fx.advance(5_000);
    fx.jobs.tick();
    assert_eq!(calls(&fx).len(), 2, "the second backoff is 10 s");
    fx.advance(5_000);
    fx.jobs.tick();
    assert_eq!(
        calls(&fx),
        [
            (queued.id.clone(), 0),
            (queued.id.clone(), 1),
            (queued.id.clone(), 2)
        ],
        "attempt 2 is the escalation"
    );
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Cancelled);
}

#[test]
fn cancel_before_the_start_is_recorded_is_applied_once_the_job_has_a_pid() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    // The job is claimed `running` but the start has not returned yet: no pid to stop.
    assert!(
        fx.jobs
            .inner
            .store
            .claim_running(&queued.id, "b", "mastbj-x", 1)
            .unwrap()
    );
    fx.jobs.cancel(&queued.id, None).unwrap();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Running);
    assert!(
        fx.exec.stopped.lock().unwrap().is_empty(),
        "nothing was signalled"
    );
    fx.jobs
        .inner
        .store
        .record_started(
            &queued.id,
            &Started {
                pid: Some(1),
                ..Started::default()
            },
        )
        .unwrap();
    fx.advance(5_000);
    fx.jobs.tick();
    assert_eq!(*fx.exec.stopped.lock().unwrap(), std::slice::from_ref(&queued.id));
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Cancelled);
}

#[test]
fn a_cancel_during_a_start_that_ends_busy_is_not_requeued() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    fx.exec.busy.store(true, Ordering::SeqCst);
    let jobs = fx.jobs.clone();
    let id = queued.id.clone();
    *fx.exec.on_start.lock().unwrap() = Some(Box::new(move || {
        jobs.cancel(&id, None).unwrap();
    }));
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Cancelled);
}

// Remote: ambiguous starts, timeouts, stop codes --------------------------------------------------

#[test]
fn a_lost_start_answer_adopts_a_started_job_requeues_a_fenced_one_and_settles_later() {
    // The answer was lost but the host runs the job: adopt it, never run it twice.
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 255, "");
    transport.reply("fence", 0, "started\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    let running = jobs.get(&queued.id).unwrap();
    assert_eq!(running.state, JobState::Running);
    assert!(running.remote_name.unwrap().contains(&queued.id));

    // The host fenced the attempt off: it never ran and never will, so it is queued again.
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 255, "");
    transport.reply("fence", 0, "fenced\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Queued);

    // Host unreachable for both calls: claimed without a pid, settled by a later probe.
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    transport.reply("start", 255, "");
    transport.reply("fence", 255, "");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    let claimed = jobs.get(&queued.id).unwrap();
    assert_eq!((claimed.state, claimed.pid), (JobState::Running, None));
    // While the fence cannot be placed the job stays claimed, whatever `status` would say.
    transport.reply("status", 0, "unknown\n");
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Running);
    clock.fetch_add(31_000, Ordering::SeqCst);
    transport.reply("fence", 0, "fenced\n");
    transport.reply("start", 1, "slot b busy: mastbj-other\n");
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Queued);
}

#[test]
fn each_start_attempt_has_a_name_of_its_own() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 1, "slot b busy: mastbj-other\n");
    jobs.enqueue(job("chat", "A", "t")).unwrap();
    jobs.tick();
    let calls = transport.cargo_calls.lock().unwrap().clone();
    let names: std::collections::HashSet<_> =
        calls.iter().map(|call| call[10].clone()).collect();
    assert_eq!((calls.len(), names.len()), (3, 3), "{calls:?}");
}

#[test]
fn name_in_use_is_adopted_only_when_the_host_shows_the_job_started() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 1, "name in use: mastbj-x\n");
    transport.reply("fence", 0, "exit 0\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Running);

    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 1, "name in use: mastbj-x\n");
    transport.reply("fence", 0, "fenced\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(
        jobs.get(&queued.id).unwrap().state,
        JobState::Queued,
        "a fenced name is not a started job"
    );
}

#[test]
fn a_busy_slot_refusal_requeues_the_job() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 1, "slot b busy: mastbj-other\n");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    let after = jobs.get(&queued.id).unwrap();
    assert_eq!(after.state, JobState::Queued);
    assert!(after.reason.unwrap().contains("busy"));
}

#[test]
fn remote_timeout_stops_the_job_and_a_stop_the_host_does_not_know_yet_is_retried() {
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    let mut new = job("chat", "A", "t");
    new.timeout_secs = Some(10);
    let queued = jobs.enqueue(new).unwrap().job;
    jobs.tick();
    transport.reply("status", 0, "running\n");
    transport.reply("stop", 2, "unknown job\n");
    let stops = || {
        transport
            .cargo_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call[0] == "stop")
            .count()
    };
    clock.fetch_add(11_000, Ordering::SeqCst);
    jobs.tick();
    assert_eq!(stops(), 1, "the timeout asks the host to stop it");
    jobs.tick();
    assert_eq!(
        stops(),
        1,
        "exit 2 is a failed stop, retried only after the backoff"
    );
    clock.fetch_add(5_000, Ordering::SeqCst);
    transport.reply("stop", 0, "stopped: exit 143\n");
    jobs.tick();
    assert_eq!(stops(), 2);
    transport.reply("status", 0, "exit 143\n");
    jobs.tick();
    let ended = jobs.get(&queued.id).unwrap();
    assert_eq!(ended.state, JobState::TimedOut);
    assert!(ended.reason.unwrap().contains("timed out after 10 s"));
}

#[test]
fn a_remote_job_cannot_carry_env_and_only_ssh_aliases_are_accepted() {
    let (_dir, jobs, _, _) = remote_fixture(desktop(3));
    let mut with_env = job("chat", "A", "t");
    with_env.env.insert("RUST_LOG".into(), "debug".into());
    assert!(matches!(
        jobs.enqueue(with_env),
        Err(BuildJobError::Invalid(_))
    ));

    for ok in ["desktop", "fedora-desktop", "build.host_1"] {
        assert_eq!(validate_ssh_alias(ok), Ok(()), "{ok}");
    }
    for bad in [
        "david@100.105.54.55",
        "100.105.54.55",
        "-oProxyCommand=x",
        "",
        "host:22",
        "a b",
        "user@desktop",
    ] {
        assert!(validate_ssh_alias(bad).is_err(), "{bad:?} must be refused");
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = BuildJobsConfig::new(
        dir.path().to_path_buf(),
        vec![HostProfile::desktop("david@100.105.54.55")],
    );
    assert!(matches!(
        BuildJobs::builder(cfg).open(),
        Err(BuildJobError::Invalid(_))
    ));
}

// Disk reserve, wake backoff ----------------------------------------------------------------------

#[test]
fn starts_planned_from_one_free_space_reading_each_reserve_10_gib() {
    let candidate = |id: &str, tree: &str, seq: i64| Candidate {
        id: id.into(),
        seq,
        worktree_key: tree.into(),
        integration: false,
        start_free_gib: None,
        lease_id: None,
    };
    let candidates = [
        candidate("j1", "A", 1),
        candidate("j2", "B", 2),
        candidate("j3", "C", 3),
    ];
    // 62 GiB: j1 sees 62, j2 sees 52, j3 sees 42 (< 50): only two start.
    let plan = plan_starts(&desktop(3), &candidates, &[], None, Ok(62.0), None);
    assert_eq!(plan.starts.len(), 2);
    assert!(matches!(
        plan.held,
        Some(Hold::DiskBelowStart { need_gib: 50, .. })
    ));
    // 90 GiB: all three start.
    let plan = plan_starts(&desktop(3), &candidates, &[], None, Ok(90.0), None);
    assert_eq!(plan.starts.len(), 3);
    // 30 GiB with a project override of 30: one start (30), the next would see 20.
    let mut low = candidates.clone();
    low.iter_mut().for_each(|c| c.start_free_gib = Some(30));
    let plan = plan_starts(&desktop(3), &low, &[], None, Ok(30.0), None);
    assert_eq!(plan.starts.len(), 1);
}

#[test]
fn a_failed_wake_is_retried_with_exponential_backoff_not_every_tick() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    fx.jobs.tick();
    fx.exec.finish(&queued.id, 0);
    fx.jobs.tick();
    fx.advance(10_000);
    fx.wake.fail.store(true, Ordering::SeqCst);
    let attempts = |fx: &Fixture| fx.wake.attempts.load(Ordering::SeqCst);
    fx.jobs.tick();
    fx.jobs.tick();
    assert_eq!(attempts(&fx), 1, "the same tick instant does not retry");
    fx.advance(1_000);
    fx.jobs.tick();
    assert_eq!(attempts(&fx), 2, "1 s after the first failure");
    fx.advance(1_000);
    fx.jobs.tick();
    assert_eq!(attempts(&fx), 2, "the next backoff is 2 s");
    fx.advance(1_000);
    fx.wake.fail.store(false, Ordering::SeqCst);
    fx.jobs.tick();
    assert_eq!(attempts(&fx), 3);
    assert_eq!(fx.wake.sent.lock().unwrap().len(), 1);
}

// Local failures, unreadable jobs, adopted starts, stop reasons --------------------------------------

#[test]
fn a_missing_script_or_ssh_fails_the_job_visibly_instead_of_claiming_it_started() {
    let missing = ProcessTransport::new(PathBuf::from("/nonexistent/remote-cargo.sh"));
    let error = missing.remote_cargo(&["status".into(), "desktop".into(), "x".into()]);
    assert!(error.unwrap_err().contains("not found"));

    // The transport reports a local error for the script: the job fails with that reason.
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    *transport.cargo_error.lock().unwrap() = Some("remote-cargo.sh not found at scripts/x".into());
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    let failed = jobs.get(&queued.id).unwrap();
    assert_eq!(failed.state, JobState::Failed, "{failed:?}");
    assert!(
        failed
            .reason
            .unwrap()
            .contains("cannot run remote-cargo.sh")
    );

}

fn stop_calls(transport: &FakeTransport) -> usize {
    transport
        .cargo_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call[0] == "stop")
        .count()
}

#[test]
fn an_unreachable_host_never_ends_a_job_and_the_stop_goes_through_once_it_answers() {
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    let mut new = job("chat", "A", "t");
    new.timeout_secs = Some(10);
    let queued = jobs.enqueue(new).unwrap().job;
    jobs.tick();
    // The desktop drops off the network: status and stop both fail with ssh's 255.
    transport.reply("status", 255, "");
    transport.reply("stop", 255, "");
    clock.fetch_add(11_000, Ordering::SeqCst);
    jobs.tick();
    for _ in 0..20 {
        clock.fetch_add(61_000, Ordering::SeqCst);
        jobs.tick();
    }
    let waiting = jobs.get(&queued.id).unwrap();
    assert_eq!(
        waiting.state,
        JobState::Running,
        "not ended while the host is silent: {waiting:?}"
    );
    assert_eq!(
        waiting.stop_attempts, 0,
        "unreachable attempts never count toward the cap"
    );
    assert_eq!(
        waiting.reason.as_deref(),
        Some("host unreachable; retrying")
    );
    assert!(stop_calls(&transport) >= 20, "retried every 60 s");
    // The host comes back with the job still running: it is stopped now, not orphaned.
    transport.reply("status", 0, "running\n");
    transport.reply("stop", 0, "stopped: exit 143\n");
    clock.fetch_add(61_000, Ordering::SeqCst);
    jobs.tick();
    assert_eq!(
        jobs.get(&queued.id).unwrap().stop_attempts,
        1,
        "the answered attempt counts"
    );
    transport.reply("status", 0, "exit 143\n");
    jobs.tick();
    let ended = jobs.get(&queued.id).unwrap();
    assert_eq!(ended.state, JobState::TimedOut, "{ended:?}");
    assert!(ended.reason.unwrap().contains("timed out after 10 s"));
}

#[test]
fn a_host_that_answers_no_ten_times_ends_the_job_and_says_it_may_still_run() {
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    let mut new = job("chat", "A", "t");
    new.timeout_secs = Some(10);
    let queued = jobs.enqueue(new).unwrap().job;
    jobs.tick();
    // The host answers, the job is "running", and stop is refused every time.
    transport.reply("status", 0, "running\n");
    transport.reply(
        "stop",
        1,
        "refusing: no recorded start time to tell pid 7 from a reused one\n",
    );
    clock.fetch_add(11_000, Ordering::SeqCst);
    jobs.tick();
    for _ in 0..15 {
        clock.fetch_add(61_000, Ordering::SeqCst);
        jobs.tick();
    }
    let ended = jobs.get(&queued.id).unwrap();
    assert_eq!(ended.state, JobState::TimedOut, "{ended:?}");
    assert!(
        ended
            .reason
            .unwrap()
            .contains("could not be stopped after 10 attempts")
    );
    assert_eq!(
        stop_calls(&transport),
        10,
        "the answered attempts are capped"
    );
}

#[test]
fn a_busy_slot_does_not_block_the_other_slots() {
    let fx = Fixture::new(desktop(3));
    fx.exec.busy_slots.lock().unwrap().insert("b".into());
    let only = fx.jobs.enqueue(job("c1", "A", "t")).unwrap().job;
    fx.jobs.tick();
    // The only job tried slot b first, was refused, and went to the next free slot in the same tick.
    let started = fx.exec.started.lock().unwrap().clone();
    assert_eq!(started, [(only.id.clone(), "c".to_string())]);
    assert_eq!(fx.jobs.get(&only.id).unwrap().state, JobState::Running);
    // With both worker slots refused it falls through to the integration slot, and the rest wait.
    fx.exec.busy_slots.lock().unwrap().insert("c".into());
    let second = fx.jobs.enqueue(job("c2", "B", "t")).unwrap().job;
    let third = fx.jobs.enqueue(job("c3", "C", "t")).unwrap().job;
    fx.jobs.tick();
    let slot_of = |id: &str| {
        fx.exec
            .started
            .lock()
            .unwrap()
            .iter()
            .find(|(j, _)| j == id)
            .map(|(_, s)| s.clone())
    };
    assert_eq!(slot_of(&second.id).as_deref(), Some("a"));
    assert_eq!(slot_of(&third.id), None);
    assert_eq!(fx.jobs.get(&third.id).unwrap().state, JobState::Queued);
}

#[test]
fn cancel_from_a_stale_running_snapshot_cancels_a_job_that_was_requeued_meanwhile() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    let store = &fx.jobs.inner.store;
    assert!(store.claim_running(&queued.id, "b", "mastbj-x", 1).unwrap());
    let stale = fx.jobs.get(&queued.id).unwrap();
    assert_eq!(stale.state, JobState::Running);
    // The start was refused and the job is queued again after the snapshot was taken.
    assert!(store.unclaim(&queued.id, "slot busy", 2).unwrap());
    let ended = fx.jobs.cancel_from(stale).unwrap();
    assert_eq!(ended.state, JobState::Cancelled, "{ended:?}");
    fx.jobs.tick();
    assert!(fx.exec.started_ids().is_empty(), "it must never start");
    // And a snapshot of a job that has already finished is returned as it is.
    let done = fx.jobs.enqueue(job("chat", "B", "u")).unwrap().job;
    fx.jobs.tick();
    fx.exec.finish(&done.id, 0);
    let stale = fx.jobs.get(&done.id).unwrap();
    fx.jobs.tick();
    assert_eq!(
        fx.jobs.cancel_from(stale).unwrap().state,
        JobState::Succeeded
    );
}

#[test]
fn the_first_running_probe_fills_in_the_pid_of_a_job_claimed_without_one() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 255, "");
    transport.reply("fence", 255, "");
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(
        jobs.get(&queued.id).unwrap().pid,
        None,
        "claimed, unconfirmed"
    );
    // The host answers again and the job is running: its pid is learned.
    transport.reply("fence", 0, "started\n");
    transport.reply("status", 0, "running\n");
    *transport.pid_reply.lock().unwrap() = Some("4321\n".into());
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().pid, Some(4321));
    // A host that later forgets it reads lost, not requeued.
    transport.reply("status", 1, "unknown");
    transport.reply("start", 1, "slot b busy: mastbj-other\n");
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Lost);
}

#[test]
fn a_write_or_wait_error_after_ssh_started_is_a_lost_answer_not_a_failed_job() {
    // ssh exits at once without reading its stdin; the script is bigger than a pipe buffer, so
    // the write fails after a successful spawn.
    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join("ssh");
    std::fs::write(&ssh, "#!/bin/sh\nexit 3\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let transport = ProcessTransport::new(PathBuf::from("/nonexistent")).with_ssh(ssh);
    let big = "x".repeat(4 * 1024 * 1024);
    let out = transport.ssh_sh("fakehost", &big, &[]).unwrap();
    assert_eq!(out.code, 255, "{out:?}");
    assert!(out.stderr.contains("writing to ssh"), "{out:?}");
    // A spawn failure is still an error: the job fails visibly.
    let missing = ProcessTransport::new(PathBuf::from("/nonexistent"))
        .with_ssh(PathBuf::from("/nonexistent/ssh"));
    assert!(missing.ssh_sh("fakehost", "true", &[]).is_err());
}

#[test]
fn an_adopted_start_records_a_pid_so_a_host_that_forgets_it_reads_lost_not_requeued() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 255, "");
    transport.reply("fence", 0, "started\n");
    *transport.pid_reply.lock().unwrap() = Some("4321\n".into());
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    assert_eq!(jobs.get(&queued.id).unwrap().pid, Some(4321));
    // The desktop rebooted and /tmp is empty: the job is lost, and is not started a second time.
    transport.reply("status", 1, "unknown");
    transport.reply("start", 1, "slot b busy: mastbj-other\n");
    jobs.tick();
    let lost = jobs.get(&queued.id).unwrap();
    assert_eq!(lost.state, JobState::Lost, "{lost:?}");
    assert!(lost.reason.unwrap().contains("no longer knows"));
}

#[test]
fn the_engines_stop_reason_decides_the_final_state_not_the_supervisors_cancel() {
    // Disk abort: the supervisor records `cancel` for the TERM it was sent; the job still fails.
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    fx.jobs.tick();
    *fx.disk.0.lock().unwrap() = 11.0;
    fx.exec
        .exit_reasons
        .lock()
        .unwrap()
        .insert(queued.id.clone(), "cancel".into());
    fx.jobs.tick();
    fx.jobs.tick();
    let aborted = fx.jobs.get(&queued.id).unwrap();
    assert_eq!(aborted.state, JobState::Failed, "{aborted:?}");
    assert!(aborted.reason.unwrap().contains("abort gate"));

    // Timeout: the same.
    let fx = Fixture::new(desktop(3));
    let mut new = job("chat", "A", "t");
    new.timeout_secs = Some(10);
    let queued = fx.jobs.enqueue(new).unwrap().job;
    fx.jobs.tick();
    fx.exec
        .exit_reasons
        .lock()
        .unwrap()
        .insert(queued.id.clone(), "cancel".into());
    fx.advance(11_000);
    fx.jobs.tick();
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::TimedOut);

    // A TERM nobody on the engine side asked for is still a cancel.
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    fx.jobs.tick();
    fx.exec
        .exit_reasons
        .lock()
        .unwrap()
        .insert(queued.id.clone(), "cancel".into());
    fx.exec.finish(&queued.id, 143);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&queued.id).unwrap().state, JobState::Cancelled);
}

#[test]
fn requeueing_a_job_with_a_pending_stop_request_ends_it_cancelled_atomically() {
    let fx = Fixture::new(desktop(3));
    let queued = fx.jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    let store = &fx.jobs.inner.store;
    assert!(store.claim_running(&queued.id, "b", "mastbj-x", 1).unwrap());
    store.set_stop_reason(&queued.id, "cancel").unwrap();
    assert!(
        !store.unclaim(&queued.id, "slot busy", 5).unwrap(),
        "not requeued"
    );
    let ended = fx.jobs.get(&queued.id).unwrap();
    assert_eq!(
        (ended.state, ended.finished_at),
        (JobState::Cancelled, Some(5))
    );
    fx.advance(10_000);
    fx.jobs.tick();
    assert_eq!(fx.wake.sent.lock().unwrap().len(), 1, "the owner is woken");

    // Without a stop request it is requeued with a clean slate.
    let other = fx.jobs.enqueue(job("chat", "B", "u")).unwrap().job;
    assert!(store.claim_running(&other.id, "b", "mastbj-y", 1).unwrap());
    assert!(store.unclaim(&other.id, "slot busy", 6).unwrap());
    let back = fx.jobs.get(&other.id).unwrap();
    assert_eq!(
        (back.state, back.stop_reason, back.slot),
        (JobState::Queued, None, None)
    );
}

// Host-level refusals, probe backoff -----------------------------------------------------------------

fn start_calls(transport: &FakeTransport) -> usize {
    transport
        .cargo_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call[0] == "start")
        .count()
}

#[test]
fn a_host_level_refusal_makes_one_start_call_per_tick_and_then_pauses_the_host() {
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    transport.reply("start", 1, "refused: 3 job(s) already run, limit 3\n");
    let first = jobs.enqueue(job("c1", "A", "t")).unwrap().job;
    let second = jobs.enqueue(job("c2", "B", "t")).unwrap().job;
    jobs.tick();
    // One start attempt for the whole host, not one per slot or per job.
    assert_eq!(start_calls(&transport), 1);
    assert_eq!(jobs.get(&first.id).unwrap().state, JobState::Queued);
    assert_eq!(jobs.get(&second.id).unwrap().state, JobState::Queued);
    assert!(matches!(jobs.hold("desktop"), Some(Hold::HostRefused(_))));
    // Ticks before the backoff ends make no start attempt at all.
    clock.fetch_add(5_000, Ordering::SeqCst);
    jobs.tick();
    jobs.tick();
    assert_eq!(start_calls(&transport), 1);
    // After it, the host is tried again, once.
    clock.fetch_add(11_000, Ordering::SeqCst);
    jobs.tick();
    assert_eq!(start_calls(&transport), 2);
    // A host that can be reached only by luck is a host-level refusal too (the answer was lost).
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 255, "");
    transport.reply("fence", 0, "fenced\n");
    jobs.enqueue(job("c1", "A", "t")).unwrap();
    jobs.tick();
    assert_eq!(start_calls(&transport), 1, "not retried on every slot");
}

#[test]
fn a_slot_level_refusal_still_falls_through_to_the_next_slot_without_pausing_the_host() {
    let (_dir, jobs, transport, _) = remote_fixture(desktop(3));
    transport.reply("start", 1, "slot b busy: mastbj-other\n");
    jobs.enqueue(job("c1", "A", "t")).unwrap();
    jobs.tick();
    assert_eq!(start_calls(&transport), 3, "b, c and a were each tried");
    assert!(!matches!(jobs.hold("desktop"), Some(Hold::HostRefused(_))));
    jobs.tick();
    assert_eq!(
        start_calls(&transport),
        6,
        "no backoff for slot-level refusals"
    );
}

#[test]
fn unreadable_jobs_and_failed_disk_probes_are_not_retried_on_every_tick() {
    let (_dir, jobs, transport, clock) = remote_fixture(desktop(3));
    let queued = jobs.enqueue(job("chat", "A", "t")).unwrap().job;
    jobs.tick();
    let status_calls = || {
        transport
            .cargo_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call[0] == "status")
            .count()
    };
    transport.reply("status", 255, "");
    jobs.tick();
    assert_eq!(status_calls(), 1);
    jobs.tick();
    jobs.tick();
    assert_eq!(
        status_calls(),
        1,
        "paused for 30 s after an unreadable answer"
    );
    clock.fetch_add(31_000, Ordering::SeqCst);
    jobs.tick();
    assert_eq!(status_calls(), 2);
    assert_eq!(jobs.get(&queued.id).unwrap().state, JobState::Running);

    // The free-space probe over ssh is cached the same way while it fails.
    struct CountingDisk(std::sync::atomic::AtomicUsize);
    impl DiskProbe for CountingDisk {
        fn free_gib(&self, _: &HostProfile) -> Result<f64, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err("ssh down".into())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let disk = Arc::new(CountingDisk(Default::default()));
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let tick_clock = clock.clone();
    let jobs = BuildJobs::builder(BuildJobsConfig::new(
        dir.path().to_path_buf(),
        vec![desktop(3)],
    ))
    .transport(Arc::new(FakeTransport::default()))
    .disk(disk.clone())
    .clock(move || tick_clock.load(Ordering::SeqCst))
    .open()
    .unwrap();
    jobs.enqueue(job("chat", "A", "t")).unwrap();
    jobs.tick();
    jobs.tick();
    assert_eq!(disk.0.load(Ordering::SeqCst), 1);
    clock.fetch_add(31_000, Ordering::SeqCst);
    jobs.tick();
    assert_eq!(disk.0.load(Ordering::SeqCst), 2);
}

// Approved builds --------------------------------------------------------------------------------

use approved::{
    ApprovedBuild, ApprovedBuildHost, ApprovedState, Binding, Decision, FrozenSpec, FrozenSuite, HeadCheck,
    IntakeKind, OwnerCheck, ShaCheck,
};

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct FakeHost {
    sha: Mutex<Option<ShaCheck>>,
    /// The rule ids `decide` answers with: the rule the tests approve under, until a test clears it.
    rule: Mutex<Option<String>>,
    /// What `branch_head` answers; `None` is the head named by the row's own commit.
    head: Mutex<Option<HeadCheck>>,
    cards: Mutex<Vec<String>>,
    closed: Mutex<Vec<String>>,
    rule_uses: Mutex<Vec<String>>,
    owners: Mutex<HashMap<String, OwnerCheck>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            sha: Mutex::default(),
            rule: Mutex::new(Some("rule-1".into())),
            head: Mutex::default(),
            cards: Mutex::default(),
            closed: Mutex::default(),
            rule_uses: Mutex::default(),
            owners: Mutex::default(),
        }
    }
}

impl ApprovedBuildHost for FakeHost {
    fn resolve_sha(&self, _: &str, _: &str) -> ShaCheck {
        self.sha.lock().unwrap().clone().unwrap_or(ShaCheck::Resolved)
    }
    fn deciding_chat(&self, frozen_by: &str, _: &str, _: &str) -> Option<String> {
        Some(frozen_by.to_owned())
    }
    fn decide(&self, _: &str, _: &FrozenSpec) -> Option<String> {
        self.rule.lock().unwrap().clone()
    }
    fn decide_in_space(&self, _: &str, _: &FrozenSpec) -> Option<String> {
        self.rule.lock().unwrap().clone()
    }
    fn owner_check(&self, chat: &str) -> OwnerCheck {
        self.owners.lock().unwrap().get(chat).cloned().unwrap_or(OwnerCheck::Live)
    }
    fn owner_moved(&self, _: &str, _: &str) {}
    fn branch_head(&self, _: &str, _: &str) -> HeadCheck {
        self.head.lock().unwrap().clone().unwrap_or_else(|| HeadCheck::At(SHA_A.into()))
    }
    fn ensure_card(&self, _: &ApprovedBuild, job: &Job) -> Result<(), String> {
        self.cards.lock().unwrap().push(job.id.clone());
        Ok(())
    }
    fn close_card(&self, job: &Job) {
        self.closed.lock().unwrap().push(job.id.clone());
    }
    fn record_rule_use(&self, _: &str, rule: &str, _: &str) {
        self.rule_uses.lock().unwrap().push(rule.to_owned());
    }
}

fn frozen_spec() -> FrozenSpec {
    FrozenSpec {
        argv: ["cargo", "test"].map(String::from).to_vec(),
        cwd: "/wt/main".into(),
        worktree_key: "/wt/main".into(),
        host: None,
        timeout_secs: None,
        branch: None,
        device_id: "device".into(),
    }
}

fn frozen() -> FrozenSuite {
    FrozenSuite::new("item", "space", "full", frozen_spec(), "manager")
}

fn bind(sha: &str, dispatch: &str, started: i64) -> Binding {
    Binding {
        item: "item".into(),
        space_id: "space".into(),
        sha: sha.into(),
        repo_dir: "/wt/main".into(),
        reviewer_chat: format!("reviewer-{dispatch}"),
        dispatch_op_id: dispatch.into(),
        dispatch_started_at: started,
        owner_chat: "manager".into(),
        branch: String::new(),
    }
}

/// Approve as the engine does: the rule-or-card decision is `rule_id`, taken for the frozen suite.
fn approve(fx: &Fixture, binding: &Binding, rule_id: Option<&str>) -> approved::Intake {
    let suite = fx.jobs.frozen_suite("item").unwrap();
    let decision = suite
        .as_ref()
        .map(|_| Decision { decided_by: "manager".into(), rule_id: rule_id.map(String::from) });
    fx.jobs.record_approval(binding, suite.as_ref(), decision.as_ref()).unwrap()
}

fn all_jobs(fx: &Fixture) -> Vec<Job> {
    fx.jobs.list(&ListFilter::default()).unwrap()
}

fn row_of(fx: &Fixture, intake: &approved::Intake) -> approved::ApprovedBuild {
    fx.jobs.approved_build(&intake.row.as_ref().unwrap().id).unwrap().unwrap()
}

#[test]
fn an_approval_replayed_or_swept_twice_makes_one_job() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let first = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    assert_eq!(first.kind, IntakeKind::Recorded);
    let again = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    assert!(again.replay, "the same dispatch and commit returns the first result");
    assert_eq!(first.row.as_ref().unwrap().id, again.row.as_ref().unwrap().id);
    fx.jobs.sweep_approved(&host);
    fx.jobs.sweep_approved(&host);
    let jobs = all_jobs(&fx);
    assert_eq!(jobs.len(), 1);
    assert_eq!((jobs[0].head_sha.as_deref(), jobs[0].state), (Some(SHA_A), JobState::Queued));
    assert_eq!(host.rule_uses.lock().unwrap().len(), 1, "a replay records no second rule use");
    assert!(host.cards.lock().unwrap().is_empty(), "a rule-approved build raises no card");
    let row = row_of(&fx, &first);
    assert_eq!((row.state, row.job_id.as_deref()), (ApprovedState::Enqueued, Some(jobs[0].id.as_str())));
}

#[test]
fn a_replayed_needs_card_job_gets_its_card_through_the_idempotent_call() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let first = approve(&fx, &bind(SHA_A, "d1", 100), None);
    fx.jobs.sweep_approved(&host);
    let jobs = all_jobs(&fx);
    assert_eq!((jobs.len(), jobs[0].state), (1, JobState::AwaitingApproval));
    assert_eq!(*host.cards.lock().unwrap(), vec![jobs[0].id.clone()]);
    // The card was never raised (a crash between the job commit and the card): the next sweep
    // asks again for the same job, and no second job appears.
    fx.jobs.sweep_approved(&host);
    assert_eq!(*host.cards.lock().unwrap(), vec![jobs[0].id.clone(); 2]);
    assert_eq!(all_jobs(&fx).len(), 1);
    assert!(row_of(&fx, &first).needs_card);
}

#[test]
fn a_late_approval_for_an_older_commit_is_created_superseded() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let newer = approve(&fx, &bind(SHA_B, "d2", 200), Some("rule-1"));
    let late = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let row = row_of(&fx, &late);
    assert_eq!(row.state, ApprovedState::Superseded);
    assert!(row.reason.unwrap().contains(SHA_B));
    fx.jobs.sweep_approved(&host);
    let jobs = all_jobs(&fx);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].head_sha.as_deref(), Some(SHA_B));
    assert_eq!(row_of(&fx, &newer).state, ApprovedState::Enqueued);
    // An approval of a superseded commit is refused and only audited.
    let refused = approve(&fx, &bind(SHA_A, "d3", 300), Some("rule-1"));
    assert_eq!((refused.kind, refused.reason.as_deref()), (IntakeKind::Refused, Some("superseded")));
}

#[test]
fn a_newer_approval_cancels_the_older_commits_queued_job() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let older = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    let newer = approve(&fx, &bind(SHA_B, "d2", 200), Some("rule-1"));
    assert_eq!(newer.cancelled.len(), 1, "the older commit's queued job is cancelled");
    assert_eq!(newer.cancelled[0].state, JobState::Cancelled);
    assert_eq!(row_of(&fx, &older).state, ApprovedState::Superseded);
    fx.jobs.sweep_approved(&host);
    let live: Vec<_> = all_jobs(&fx).into_iter().filter(|job| job.state == JobState::Queued).collect();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].head_sha.as_deref(), Some(SHA_B));
}

fn manual_twin(space: &str) -> NewJob {
    NewJob {
        op_id: "manual".into(),
        chat_id: "other-chat".into(),
        space_id: space.into(),
        device_id: "device".into(),
        worktree_key: "/wt/main".into(),
        cwd: "/wt/main".into(),
        head_sha: Some(SHA_A.into()),
        argv: ["cargo", "test"].map(String::from).to_vec(),
        wake: true,
        ..Default::default()
    }
}

#[test]
fn adoption_uses_the_whole_coalescing_key_and_never_crosses_spaces() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let elsewhere = fx.jobs.enqueue(manual_twin("another-space")).unwrap().job;
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 2, "a twin in another Space is not adopted");
    assert_ne!(row_of(&fx, &intake).job_id.as_deref(), Some(elsewhere.id.as_str()));

    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let twin = fx.jobs.enqueue(manual_twin("space")).unwrap().job;
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1, "the same build in the same Space is adopted");
    assert_eq!(row_of(&fx, &intake).job_id.as_deref(), Some(twin.id.as_str()));
    assert!(fx.jobs.is_waiter(&twin.id, "manager").unwrap(), "the owner waits on the adopted job");
}

#[test]
fn binding_a_no_suite_row_decides_it_and_aborts_when_the_suite_changed_since_the_match() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    let blocked = fx.jobs.record_approval(&bind(SHA_A, "d1", 100), None, None).unwrap();
    let row = row_of(&fx, &blocked);
    assert_eq!((row.state, row.reason.as_deref()), (ApprovedState::Blocked, Some("no frozen suite")));
    fx.jobs.sweep_approved(&host);
    assert!(all_jobs(&fx).is_empty(), "nothing is built without a frozen suite");

    let first = frozen();
    fx.jobs.freeze_suite(&first).unwrap();
    let mut changed_spec = frozen_spec();
    changed_spec.argv.push("--all".into());
    let second = FrozenSuite::new("item", "space", "full", changed_spec, "manager");
    fx.jobs.freeze_suite(&second).unwrap();
    let decision = Decision { decided_by: "manager".into(), rule_id: None };
    let stale = fx.jobs.inner.store.bind_no_suite(&row.id, &first, &decision, 1);
    assert!(matches!(stale, Err(BuildJobError::NotFound(_))), "the match was for a suite that is gone");

    *host.rule.lock().unwrap() = Some("rule-9".into());
    fx.jobs.sweep_approved(&host);
    let bound = fx.jobs.approved_build(&row.id).unwrap().unwrap();
    assert_eq!((bound.argv_hash.as_str(), bound.rule_id.as_deref()), (second.argv_hash.as_str(), Some("rule-9")));
    assert!(!bound.needs_card);
    fx.jobs.sweep_approved(&host);
    let jobs = all_jobs(&fx);
    assert_eq!((jobs.len(), jobs[0].state), (1, JobState::Queued));
    assert_eq!(jobs[0].argv.last().map(String::as_str), Some("--all"));
}

#[test]
fn a_refusal_takes_no_slot_and_a_withdrawn_row_is_revived_only_by_a_fresh_approval() {
    let fx = Fixture::new(desktop(2));
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let first = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let second = approve(&fx, &bind(SHA_A, "d2", 110), Some("rule-1"));
    assert_eq!(first.row.as_ref().unwrap().id, second.row.as_ref().unwrap().id, "one row, two approvers");
    assert_eq!(fx.jobs.approvers_of(&first.row.as_ref().unwrap().id).unwrap().len(), 2);
    let kept = fx.jobs.record_rejection(&bind(SHA_A, "d1", 100)).unwrap();
    assert_eq!(kept.kind, IntakeKind::NoChange, "another dispatch still approves");
    let gone = fx.jobs.record_rejection(&bind(SHA_A, "d2", 110)).unwrap();
    assert_eq!((gone.kind, gone.row.unwrap().state), (IntakeKind::Withdrawn, ApprovedState::Withdrawn));

    let retried = fx.jobs.retry_approved("item", SHA_A, "full", "manager", "op1").unwrap();
    assert!(retried.unwrap_err().contains("withdrawn by rejection"));
    // A dispatch that rejected cannot approve; the refusal is audited and takes no slot.
    let refused = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    assert_eq!((refused.kind, refused.reason.as_deref()), (IntakeKind::Refused, Some("rejected earlier")));
    assert_eq!(fx.jobs.refusals_of("reviewer-d1").unwrap().len(), 1);
    // A fresh approval from a new dispatch revives the same row.
    let revived = approve(&fx, &bind(SHA_A, "d3", 300), Some("rule-1"));
    let row = row_of(&fx, &revived);
    assert_eq!((row.id.as_str(), row.state), (first.row.as_ref().unwrap().id.as_str(), ApprovedState::Pending));
}

#[test]
fn refusals_are_bounded_per_caller() {
    let fx = Fixture::new(desktop(1));
    for n in 0..25 {
        fx.jobs.record_refusal("reviewer", "not the reviewer", &format!("attempt {n}")).unwrap();
    }
    let kept = fx.jobs.refusals_of("reviewer").unwrap();
    assert_eq!(kept.len(), approved::REFUSAL_KEEP_PER_CALLER as usize);
    assert_eq!(kept[0].1, "attempt 24", "the newest are kept");
}

#[test]
fn a_rejection_after_the_build_finished_only_flags_the_row() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    fx.jobs.tick();
    let id = all_jobs(&fx)[0].id.clone();
    fx.exec.finish(&id, 0);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&id).unwrap().state, JobState::Succeeded);
    fx.jobs.record_rejection(&bind(SHA_A, "d1", 100)).unwrap();
    let row = row_of(&fx, &intake);
    assert_eq!(row.state, ApprovedState::Enqueued);
    assert!(row.flagged.is_some());
}

#[test]
fn a_hand_off_keeps_a_sent_wake_sent_and_a_pending_wake_pending() {
    for failing in [false, true] {
        let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
        fx.jobs.freeze_suite(&frozen()).unwrap();
        let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
        fx.jobs.sweep_approved(&host);
        fx.jobs.tick();
        let id = all_jobs(&fx)[0].id.clone();
        fx.wake.fail.store(failing, Ordering::SeqCst);
        fx.exec.finish(&id, 0);
        fx.jobs.tick();
        fx.advance(10_000);
        fx.jobs.tick();
        let row = row_of(&fx, &intake);
        let now = fx.clock.load(Ordering::SeqCst);
        assert!(fx.jobs.inner.store.repoint_owner(&row.id, "manager", "successor", now).unwrap());
        assert!(fx.jobs.is_waiter(&id, "successor").unwrap());
        assert!(!fx.jobs.is_waiter(&id, "manager").unwrap());
        fx.wake.fail.store(false, Ordering::SeqCst);
        fx.advance(10_000);
        fx.jobs.tick();
        let sent = fx.wake.sent.lock().unwrap().clone();
        if failing {
            assert_eq!(sent.iter().filter(|(chat, _, _)| chat == "successor").count(), 1, "pending stays pending");
        } else {
            assert_eq!(sent.len(), 1, "a wake already delivered is not resent to the successor");
            assert_eq!(sent[0].0, "manager");
        }
    }
}

/// A second engine on the same store, as after a restart.
fn reopened(fx: &Fixture) -> BuildJobs {
    let exec = Arc::new(FakeExecutor::default()) as Arc<dyn Executor>;
    Fixture::build(fx._dir.path(), desktop(2), Some(exec), Some(fx.clock.clone())).0
}

#[test]
fn a_restart_neither_loses_nor_repeats_an_approval() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    // The engine stopped before any sweep: the stored approval is all that is left.
    let after_restart = reopened(&fx);
    after_restart.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1, "the restarted engine builds the approval");
    // And once more: the job is linked, so nothing is made again.
    let after_second_restart = reopened(&fx);
    after_second_restart.sweep_approved(&host);
    after_second_restart.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1);
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Enqueued);
}

#[test]
fn a_job_that_exists_but_was_never_linked_is_linked_by_the_sweep_not_made_again() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let row = row_of(&fx, &intake);
    // The job was committed under the row's operation id but the link is missing.
    let orphan = NewJob { op_id: row.op_id(), head_sha: Some(SHA_A.into()), ..manual_twin("space") };
    let orphan = fx.jobs.enqueue(NewJob { chat_id: "manager".into(), ..orphan }).unwrap().job;
    assert_eq!(row_of(&fx, &intake).job_id, None);
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1, "a replay links and creates nothing");
    let linked = row_of(&fx, &intake);
    assert_eq!((linked.state, linked.job_id.as_deref()), (ApprovedState::Enqueued, Some(orphan.id.as_str())));
    assert!(host.rule_uses.lock().unwrap().is_empty(), "a replay records no rule use");
}

#[test]
fn a_stale_ref_blocks_the_row_and_clears_when_the_commit_resolves() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    *host.sha.lock().unwrap() = Some(ShaCheck::Missing);
    fx.jobs.sweep_approved(&host);
    let row = row_of(&fx, &intake);
    assert_eq!(row.state, ApprovedState::Blocked);
    assert!(row.reason.unwrap().contains("does not resolve"));
    assert!(all_jobs(&fx).is_empty(), "never enqueued against a guess");
    *host.sha.lock().unwrap() = None;
    fx.advance(31_000);
    fx.jobs.sweep_approved(&host);
    let row = row_of(&fx, &intake);
    assert_eq!(row.state, ApprovedState::Enqueued);
    assert_eq!(all_jobs(&fx).len(), 1);
}

#[test]
fn a_cancelled_or_denied_build_is_never_enqueued_again() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    // A denied approval card cancels the job awaiting it.
    let denied = approve(&fx, &bind(SHA_A, "d1", 100), None);
    fx.jobs.sweep_approved(&host);
    let id = all_jobs(&fx)[0].id.clone();
    fx.jobs.deny(&id, "approval was declined").unwrap();
    fx.jobs.sweep_approved(&host);
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1, "no second job for a denied one");
    assert_eq!(fx.jobs.get(&id).unwrap().state, JobState::Cancelled);
    assert!(host.closed.lock().unwrap().contains(&id), "its card is closed");
    assert_eq!(row_of(&fx, &denied).state, ApprovedState::Enqueued);
    // Approving the same commit again from another review reads "already ran".
    let again = approve(&fx, &bind(SHA_A, "d2", 200), None);
    assert_eq!((again.kind, again.reason.as_deref()), (IntakeKind::Refused, Some("already ran")));

    // A user cancel of a queued job is final in the same way.
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    let id = all_jobs(&fx)[0].id.clone();
    fx.jobs.cancel(&id, None).unwrap();
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1);
    assert_eq!(fx.jobs.get(&id).unwrap().state, JobState::Cancelled);
}

#[test]
fn a_limit_leaves_the_row_pending_until_room_appears() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let mut filler = Vec::new();
    for n in 0..100 {
        match fx.jobs.enqueue(job("manager", &format!("t{n}"), "filler")) {
            Ok(queued) => filler.push(queued.job),
            Err(BuildJobError::Limit(_)) => break,
            Err(error) => panic!("{error}"),
        }
    }
    assert!(!filler.is_empty());
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    let row = row_of(&fx, &intake);
    assert_eq!((row.state, row.job_id), (ApprovedState::Pending, None));
    fx.jobs.cancel(&filler[0].id, None).unwrap();
    fx.jobs.sweep_approved(&host);
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Enqueued);
}

#[test]
fn a_re_freeze_blocks_a_pending_row_and_never_builds_the_old_command() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let mut changed = frozen_spec();
    changed.argv.push("--release".into());
    fx.jobs.freeze_suite(&FrozenSuite::new("item", "space", "full", changed, "manager")).unwrap();
    let row = row_of(&fx, &intake);
    assert_eq!(row.state, ApprovedState::Blocked);
    assert!(row.reason.unwrap().contains("frozen suite changed"));
    fx.jobs.sweep_approved(&host);
    fx.jobs.sweep_approved(&host);
    assert!(all_jobs(&fx).is_empty(), "the command the reviewer approved under is gone");
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Blocked);
}

#[test]
fn a_revived_approval_waits_again_on_a_job_it_was_detached_from() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    let id = all_jobs(&fx)[0].id.clone();
    // Another chat shares the queued job, so the withdraw only detaches the owner.
    let shared = NewJob { op_id: "second".into(), chat_id: "other-chat".into(), ..manual_twin("space") };
    assert!(fx.jobs.enqueue(shared).unwrap().coalesced);
    let withdrawn = fx.jobs.record_rejection(&bind(SHA_A, "d1", 100)).unwrap();
    assert_eq!(withdrawn.kind, IntakeKind::Withdrawn);
    assert!(!fx.jobs.is_waiter(&id, "manager").unwrap());
    let revived = approve(&fx, &bind(SHA_A, "d3", 300), Some("rule-1"));
    assert_eq!(revived.kind, IntakeKind::Recorded);
    assert!(fx.jobs.is_waiter(&id, "manager").unwrap(), "the owner is woken when the job ends");
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Enqueued);
}

#[test]
fn a_newer_approval_leaves_a_commit_that_already_ran_as_it_was() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let older = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    fx.jobs.tick();
    let id = all_jobs(&fx)[0].id.clone();
    fx.exec.finish(&id, 0);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&id).unwrap().state, JobState::Succeeded);
    approve(&fx, &bind(SHA_B, "d2", 200), Some("rule-1"));
    assert_eq!(row_of(&fx, &older).state, ApprovedState::Enqueued, "a build that ran is not superseded");
    let again = approve(&fx, &bind(SHA_A, "d3", 300), Some("rule-1"));
    assert_eq!((again.kind, again.reason.as_deref()), (IntakeKind::Refused, Some("already ran")));
}

#[test]
fn a_limit_never_refuses_adopting_a_job_that_already_exists() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let twin = fx.jobs.enqueue(manual_twin("space")).unwrap().job;
    for n in 0..100 {
        match fx.jobs.enqueue(job("manager", &format!("t{n}"), "filler")) {
            Ok(_) => {}
            Err(BuildJobError::Limit(_)) => break,
            Err(error) => panic!("{error}"),
        }
    }
    assert!(
        matches!(fx.jobs.enqueue(job("manager", "over", "filler")), Err(BuildJobError::Limit(_))),
        "the limit is in force for a new build"
    );
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    let row = row_of(&fx, &intake);
    assert_eq!((row.state, row.job_id.as_deref()), (ApprovedState::Enqueued, Some(twin.id.as_str())));
    assert!(fx.jobs.is_waiter(&twin.id, "manager").unwrap());
}

#[test]
fn a_twin_that_already_succeeded_is_adopted_and_its_new_waiter_is_woken() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let twin = fx.jobs.enqueue(NewJob { wake: false, ..manual_twin("space") }).unwrap().job;
    fx.jobs.tick();
    fx.exec.finish(&twin.id, 0);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&twin.id).unwrap().state, JobState::Succeeded);
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1, "a build that already succeeded is not built again");
    assert_eq!(row_of(&fx, &intake).job_id.as_deref(), Some(twin.id.as_str()));
    fx.jobs.tick();
    assert!(
        fx.wake.sent.lock().unwrap().is_empty(),
        "the wake waits out the batch window like any other"
    );
    fx.advance(10_000);
    fx.jobs.tick();
    assert!(
        fx.wake.sent.lock().unwrap().iter().any(|(chat, _, _)| chat == "manager"),
        "the owner hears of a job that will not finish again"
    );
}

#[test]
fn a_failed_twin_is_not_adopted_and_the_row_builds_its_own_job() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let twin = fx.jobs.enqueue(manual_twin("space")).unwrap().job;
    fx.jobs.tick();
    fx.exec.finish(&twin.id, 1);
    fx.jobs.tick();
    assert_eq!(fx.jobs.get(&twin.id).unwrap().state, JobState::Failed);
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 2);
    assert_ne!(row_of(&fx, &intake).job_id.as_deref(), Some(twin.id.as_str()));
}

#[test]
fn a_retry_is_refused_on_a_stop_that_never_took_and_the_reason_text_is_never_read() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    fx.jobs.tick();
    let id = all_jobs(&fx)[0].id.clone();
    let store = &fx.jobs.inner.store;
    for _ in 0..super::MAX_STOP_ATTEMPTS {
        store.record_stop_attempt(&id, fx.jobs.now(), true, false).unwrap();
    }
    store.finish(&id, JobState::TimedOut, None, None, Some("timed out"), None, fx.jobs.now()).unwrap();
    let refused = fx.jobs.retry_approved("item", SHA_A, "full", "manager", "op1").unwrap();
    assert!(refused.unwrap_err().contains("may still be running"));

    // The same words in a reason, with no stop evidence, do not block a retry.
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    fx.jobs.tick();
    let id = all_jobs(&fx)[0].id.clone();
    fx.jobs
        .inner
        .store
        .finish(&id, JobState::Failed, None, None, Some("the host may still be running it"), None, fx.jobs.now())
        .unwrap();
    let retried = fx.jobs.retry_approved("item", SHA_A, "full", "manager", "op2").unwrap();
    assert!(retried.is_ok(), "{retried:?}");
}

#[test]
fn the_recovery_signal_resolves_only_after_serve_has_recovered() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let fx = Fixture::new(desktop(1));
        let waiting = tokio::spawn({
            let jobs = fx.jobs.clone();
            async move { jobs.wait_recovered().await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "nothing has recovered yet");
        let served = fx.jobs.serve(|_| {});
        tokio::time::timeout(std::time::Duration::from_secs(10), waiting).await.unwrap().unwrap();
        fx.jobs.stop();
        served.abort();
    });
}

#[test]
fn a_withdraw_racing_the_sweep_never_leaves_a_live_job() {
    for round in 0..20 {
        let (fx, host) = (Fixture::new(desktop(2)), Arc::new(FakeHost::default()));
        fx.jobs.freeze_suite(&frozen()).unwrap();
        approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
        let (jobs, swept) = (fx.jobs.clone(), host.clone());
        let sweeper = std::thread::spawn(move || {
            for _ in 0..5 {
                jobs.sweep_approved(&*swept);
            }
        });
        fx.jobs.record_rejection(&bind(SHA_A, "d1", 100)).unwrap();
        sweeper.join().unwrap();
        fx.jobs.sweep_approved(&*host);
        let jobs = all_jobs(&fx);
        let live: Vec<_> = jobs.iter().filter(|job| !job.state.is_terminal()).collect();
        assert!(live.is_empty(), "round {round}: a withdrawn approval left {live:?}");
        assert!(jobs.len() <= 1, "round {round}: {jobs:?}");
    }
}

#[test]
fn two_sweeps_at_once_make_one_job() {
    for round in 0..20 {
        let (fx, host) = (Fixture::new(desktop(2)), Arc::new(FakeHost::default()));
        fx.jobs.freeze_suite(&frozen()).unwrap();
        let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
        let sweepers: Vec<_> = (0..2)
            .map(|_| {
                let (jobs, swept) = (fx.jobs.clone(), host.clone());
                std::thread::spawn(move || jobs.sweep_approved(&*swept))
            })
            .collect();
        for sweeper in sweepers {
            sweeper.join().unwrap();
        }
        let jobs = all_jobs(&fx);
        assert_eq!(jobs.len(), 1, "round {round}: {jobs:?}");
        assert_eq!(row_of(&fx, &intake).job_id.as_deref(), Some(jobs[0].id.as_str()));
    }
}

#[test]
fn a_manager_withdraw_calls_off_a_request_with_no_job_and_only_a_new_review_revives_it() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let first = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let id = first.row.as_ref().unwrap().id.clone();
    assert_eq!(fx.jobs.withdraw_approved("item", SHA_A).unwrap().0, 1);
    let row = row_of(&fx, &first);
    assert_eq!((row.state, row.reason.as_deref()), (ApprovedState::Withdrawn, Some("withdrawn by the Manager")));
    assert!(fx.jobs.approvers_of(&id).unwrap().is_empty(), "the old approvals go with it");
    fx.jobs.sweep_approved(&host);
    assert!(all_jobs(&fx).is_empty(), "a withdrawn request is never built");
    // The same review's approval, sent again, is a replay and revives nothing.
    approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    assert_eq!(row_of(&fx, &first).state, ApprovedState::Withdrawn);
    // A fresh approval from a new review does.
    approve(&fx, &bind(SHA_A, "d2", 200), Some("rule-1"));
    assert_eq!(row_of(&fx, &first).state, ApprovedState::Pending);
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1);
    // With a job still waiting to start, withdraw cancels it through the sole-waiter rule.
    let id = all_jobs(&fx)[0].id.clone();
    let (withdrawn, cancelled) = fx.jobs.withdraw_approved("item", SHA_A).unwrap();
    assert_eq!((withdrawn, cancelled.len()), (1, 1));
    assert_eq!(fx.jobs.get(&id).unwrap().state, JobState::Cancelled);
    assert_eq!(row_of(&fx, &first).state, ApprovedState::Withdrawn);
    // A running build is left to build_cancel.
    approve(&fx, &bind(SHA_B, "d3", 300), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    fx.jobs.tick();
    assert_eq!(fx.running().len(), 1);
    assert_eq!(fx.jobs.withdraw_approved("item", SHA_B).unwrap().0, 0);
}

#[test]
fn a_moved_branch_supersedes_a_row_with_no_job_and_an_unreadable_one_blocks_then_clears() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let on_branch = |sha: &str, dispatch: &str, started: i64| Binding {
        branch: "feature".into(),
        ..bind(sha, dispatch, started)
    };
    let moved = approve(&fx, &on_branch(SHA_A, "d1", 100), Some("rule-1"));
    *host.head.lock().unwrap() = Some(HeadCheck::At(SHA_B.into()));
    fx.jobs.sweep_approved(&host);
    let row = row_of(&fx, &moved);
    assert_eq!(row.state, ApprovedState::Superseded);
    assert!(row.reason.unwrap().contains(SHA_B), "it says where the branch went");
    assert!(all_jobs(&fx).is_empty());

    let newer = approve(&fx, &on_branch(SHA_B, "d2", 200), Some("rule-1"));
    *host.head.lock().unwrap() = Some(HeadCheck::Missing);
    fx.jobs.sweep_approved(&host);
    let row = row_of(&fx, &newer);
    assert_eq!(row.state, ApprovedState::Blocked);
    assert!(row.reason.unwrap().contains("does not exist"));
    *host.head.lock().unwrap() = Some(HeadCheck::At(SHA_B.into()));
    fx.advance(31_000);
    fx.jobs.sweep_approved(&host);
    assert_eq!(row_of(&fx, &newer).state, ApprovedState::Enqueued, "it clears when the branch reads again");
    assert_eq!(all_jobs(&fx).len(), 1);
}

#[test]
fn a_rule_that_no_longer_matches_at_dispatch_falls_back_to_a_card_not_blocked() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    assert!(!row_of(&fx, &intake).needs_card);
    *host.rule.lock().unwrap() = None; // the Space rule was removed after the approval
    fx.jobs.sweep_approved(&host);
    let jobs = all_jobs(&fx);
    assert_eq!((jobs.len(), jobs[0].state), (1, JobState::AwaitingApproval));
    assert_eq!(*host.cards.lock().unwrap(), vec![jobs[0].id.clone()]);
    let row = row_of(&fx, &intake);
    assert_eq!((row.state, row.rule_id.clone(), row.needs_card), (ApprovedState::Enqueued, None, true));
    assert!(host.rule_uses.lock().unwrap().is_empty(), "no rule was used");
}

#[test]
fn a_successors_re_freeze_of_the_same_command_blocks_nothing_but_another_timeout_does() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let mut elsewhere = frozen_spec();
    elsewhere.cwd = "/wt/other".into();
    elsewhere.worktree_key = "/wt/other".into();
    elsewhere.branch = Some("successor-branch".into());
    elsewhere.device_id = "another-device".into();
    assert_eq!(elsewhere.hash(), frozen_spec().hash(), "where it was frozen is not part of the suite");
    fx.jobs.freeze_suite(&FrozenSuite::new("item", "space", "full", elsewhere, "successor")).unwrap();
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Pending);
    fx.jobs.sweep_approved(&host);
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Enqueued);

    let (fx, _host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let mut slower = frozen_spec();
    slower.timeout_secs = Some(5);
    assert_ne!(slower.hash(), frozen_spec().hash());
    fx.jobs.freeze_suite(&FrozenSuite::new("item", "space", "full", slower, "manager")).unwrap();
    assert_eq!(row_of(&fx, &intake).state, ApprovedState::Blocked);
}

#[test]
fn a_build_the_host_refused_to_start_reads_blocked_and_retries_as_the_next_generation() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    let id = all_jobs(&fx)[0].id.clone();
    // What a start the host refuses looks like: claimed, then failed with no process ever seen.
    let now = fx.clock.load(Ordering::SeqCst);
    assert!(fx.jobs.inner.store.claim_running(&id, "a", "remote-1", now).unwrap());
    fx.jobs.inner.store.finish(&id, JobState::Failed, None, None, Some("could not check out"), None, now).unwrap();
    let job = fx.jobs.get(&id).unwrap();
    assert!(job.failed_before_start());
    let row = row_of(&fx, &intake);
    assert_eq!(row.view_state(Some(&job)), "blocked", "visible, not a silent failure");
    assert!(row.view_reason(Some(&job)).unwrap().contains("retry"));
    // The Manager's retry is the way forward, and it makes a second job once.
    let retried = fx.jobs.retry_approved("item", SHA_A, "full", "manager", "op-r").unwrap();
    assert_eq!(retried.unwrap().0.generation, 1);
    fx.jobs.sweep_approved(&host);
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 2);
}

#[test]
fn a_manual_build_of_an_abbreviated_commit_is_adopted_and_a_foreign_unapproved_job_is_not() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let abbreviated = NewJob { head_sha: Some(SHA_A[..12].into()), ..manual_twin("space") };
    let twin = fx.jobs.enqueue(abbreviated).unwrap().job;
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1, "the abbreviation of the full commit is the same build");
    assert_eq!(row_of(&fx, &intake).job_id.as_deref(), Some(twin.id.as_str()));
    assert!(fx.jobs.is_waiter(&twin.id, "manager").unwrap(), "the owner waits on the adopted job");

    // Another chat's job that still waits for its own approval may never run: it is no twin.
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let foreign = fx.jobs.enqueue(NewJob { awaiting_approval: true, ..manual_twin("space") }).unwrap().job;
    assert_eq!(foreign.state, JobState::AwaitingApproval);
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 2);
    assert_ne!(row_of(&fx, &intake).job_id.as_deref(), Some(foreign.id.as_str()));
    // And a shorter prefix than seven digits never matches anything.
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    fx.jobs.enqueue(NewJob { head_sha: Some(SHA_A[..6].into()), ..manual_twin("space") }).unwrap();
    approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    fx.jobs.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 2);
}

#[test]
fn a_sweep_racing_a_withdraw_never_leaves_a_live_job_behind_a_withdrawn_request() {
    for round in 0..20 {
        let (fx, host) = (Fixture::new(desktop(2)), Arc::new(FakeHost::default()));
        fx.jobs.freeze_suite(&frozen()).unwrap();
        let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
        let sweeper = {
            let (jobs, swept) = (fx.jobs.clone(), host.clone());
            std::thread::spawn(move || jobs.sweep_approved(&*swept))
        };
        let withdrawer = {
            let jobs = fx.jobs.clone();
            std::thread::spawn(move || jobs.withdraw_approved("item", SHA_A).unwrap())
        };
        sweeper.join().unwrap();
        let (withdrawn, _) = withdrawer.join().unwrap();
        assert_eq!(withdrawn, 1, "round {round}");
        assert_eq!(row_of(&fx, &intake).state, ApprovedState::Withdrawn, "round {round}");
        let jobs = all_jobs(&fx);
        assert!(
            jobs.iter().all(|job| job.state == JobState::Cancelled),
            "round {round}: a withdrawn request has no live build: {jobs:?}"
        );
        // A later sweep never builds it.
        fx.jobs.sweep_approved(&*host);
        assert!(all_jobs(&fx).iter().all(|job| job.state == JobState::Cancelled), "round {round}");
    }
}

#[test]
fn a_store_from_before_the_hash_change_is_re_hashed_once_on_open_and_blocks_nothing() {
    let (fx, host) = (Fixture::new(desktop(2)), FakeHost::default());
    fx.jobs.freeze_suite(&frozen()).unwrap();
    let intake = approve(&fx, &bind(SHA_A, "d1", 100), Some("rule-1"));
    let want = frozen_spec().hash();
    // An earlier commit hashed the whole spec, so its stored hashes are not the current ones.
    let db = rusqlite::Connection::open(fx._dir.path().join("build-jobs.sqlite3")).unwrap();
    db.execute("UPDATE frozen_suites SET argv_hash='old-whole-spec-hash'", []).unwrap();
    db.execute("UPDATE approved_builds SET argv_hash='old-whole-spec-hash'", []).unwrap();
    drop(db);
    let restarted = reopened(&fx);
    assert_eq!(restarted.frozen_suite("item").unwrap().unwrap().argv_hash, want);
    let row = restarted.approved_build(&intake.row.as_ref().unwrap().id).unwrap().unwrap();
    assert_eq!((row.argv_hash.as_str(), row.state), (want.as_str(), ApprovedState::Pending));
    // The approval is built, not blocked for a change nobody made.
    restarted.sweep_approved(&host);
    assert_eq!(all_jobs(&fx).len(), 1);
    let row = restarted.approved_build(&row.id).unwrap().unwrap();
    assert_eq!(row.state, ApprovedState::Enqueued);
    // Opening again changes nothing.
    let again = reopened(&fx);
    assert_eq!(again.frozen_suite("item").unwrap().unwrap().argv_hash, want);
}

#[test]
fn an_unknown_build_host_error_names_the_configured_hosts() {
    let text = unknown_host_message("fedora", ["desktop", "mac"].into_iter());
    assert!(text.starts_with("unknown build host fedora: "), "{text}");
    assert!(text.contains("`desktop`, `mac`"), "{text}");
    assert!(text.contains("list_devices"), "{text}");
    assert_eq!(
        unknown_host_message("fedora", std::iter::empty()),
        "unknown build host fedora: no build host is configured"
    );
}

#[test]
fn a_missing_or_disabled_build_queue_says_which_file_to_create() {
    let dir = tempfile::tempdir().unwrap();
    let Err(missing) = startup::load(dir.path()) else { panic!("no file is not a profile") };
    let text = missing.to_string();
    let file = dir.path().join(startup::SETTINGS_FILE);
    assert!(text.contains(&format!("there is no {}", file.display())), "{text}");
    assert!(text.contains("Create that file") && text.contains("docs/mcp.md"), "{text}");
    std::fs::write(&file, r#"{"enabled": false}"#).unwrap();
    let Err(disabled) = startup::load(dir.path()) else { panic!("a disabled file is not a profile") };
    let text = disabled.to_string();
    assert!(text.contains("\"enabled\": true") && text.contains("docs/mcp.md"), "{text}");
}
