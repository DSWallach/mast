//! Owned agent processes.
pub use std::process::Stdio;
pub use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[cfg(unix)]
fn child_file_limit(soft: libc::rlim_t, hard: libc::rlim_t) -> libc::rlim_t {
    soft.max(hard.min(8192))
}

/// Configure only the child. The hook uses async-signal-safe libc calls after fork.
#[cfg(unix)]
pub(crate) fn raise_child_file_limit(command: &mut Command) {
    // SAFETY: the hook only calls getrlimit, setrlimit and write, without
    // allocation or locks, and always permits the child to continue.
    unsafe {
        command.pre_exec(|| {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                let message = b"debug: could not read child open-file limit\n";
                libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len());
            } else {
                limit.rlim_cur = child_file_limit(limit.rlim_cur, limit.rlim_max);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    let message = b"debug: could not raise child open-file limit\n";
                    libc::write(libc::STDERR_FILENO, message.as_ptr().cast(), message.len());
                }
            }
            Ok(())
        });
    }
}

/// Make `command`'s child die with this process.
///
/// The child leads a private process group (so one signal reaches every
/// descendant) and, on Linux, receives SIGKILL when the spawning thread dies
/// (`PR_SET_PDEATHSIG`). Linux delivers that signal per spawning *thread*, so
/// [`spawn`] forks from one process-lifetime thread. The group is torn down by [`GroupChild`] on drop and by the
/// [`spawn`] watchdog if this process is killed outright.
#[cfg(unix)]
pub(crate) fn die_with_parent(command: &mut Command) {
    command.process_group(0);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getpid has no preconditions.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the hook only calls prctl and getppid.
        unsafe {
            command.pre_exec(move || set_parent_death_signal(libc::SIGKILL, parent));
        }
    }
}

/// Ask the kernel to signal this (post-fork) process when `parent` dies, and
/// close the race where it already died before the request took effect.
#[cfg(target_os = "linux")]
fn set_parent_death_signal(signal: libc::c_int, parent: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: prctl and getppid are async-signal-safe and touch no memory.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::getppid() != parent {
            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
        }
    }
    Ok(())
}

/// Spawn `command` so it dies with this process, and take ownership of its
/// process group.
///
/// On Linux the fork happens on one process-lifetime thread: PDEATHSIG fires
/// when the *spawning thread* exits, and the caller may be a tokio blocking
/// thread that idles out after seconds.
pub(crate) fn spawn(command: &mut Command) -> std::io::Result<GroupChild> {
    #[cfg(unix)]
    {
        die_with_parent(command);
        let child = spawn_on_stable_thread(command)?;
        if let Some(group) = child.group {
            watchdog::start(-group);
        }
        Ok(child)
    }
    #[cfg(not(unix))]
    Ok(GroupChild { inner: command.spawn()? })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn spawn_on_stable_thread(command: &mut Command) -> std::io::Result<GroupChild> {
    command.spawn().map(GroupChild::adopt)
}

#[cfg(target_os = "linux")]
fn spawn_on_stable_thread(command: &mut Command) -> std::io::Result<GroupChild> {
    use std::sync::{OnceLock, mpsc};

    struct Job {
        command: *mut Command,
        runtime: tokio::runtime::Handle,
        done: mpsc::SyncSender<std::io::Result<GroupChild>>,
    }
    // SAFETY: the submitting thread blocks on `done` until the job has run, so
    // the pointer outlives its use and nothing else touches the command.
    unsafe impl Send for Job {}

    static SPAWNER: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    let sender = SPAWNER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("mast-child-spawner".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let _enter = job.runtime.enter();
                    // A panic must neither kill this thread nor leave the
                    // caller waiting: report it as that caller's spawn error.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        // SAFETY: see `Job`.
                        unsafe { &mut *job.command }.spawn().map(GroupChild::adopt)
                    }))
                    .unwrap_or_else(|_| Err(std::io::Error::other("child spawn panicked")));
                    let _ = job.done.send(result);
                }
            })
            .ok()
            .map(|_| tx)
    });
    // No runtime or no spawner thread: spawn inline (tokio would fail the
    // former itself); the group and watchdog still apply.
    let (Some(sender), Ok(runtime)) = (sender, tokio::runtime::Handle::try_current()) else {
        tracing::warn!("child spawner thread unavailable; spawning inline");
        return command.spawn().map(GroupChild::adopt);
    };
    let (done, wait) = mpsc::sync_channel(1);
    let job = Job { command, runtime, done };
    if sender.send(job).is_err() {
        tracing::warn!("child spawner thread has exited; spawning inline");
        return command.spawn().map(GroupChild::adopt);
    }
    wait.recv().unwrap_or_else(|_| Err(std::io::Error::other("child spawner thread exited")))
}

/// A spawned harness child. Dropping it kills the whole process group
/// (when the child leads one), not just the direct child.
pub struct GroupChild {
    inner: Child,
    /// Negative pgid, kept after the leader is reaped so descendants cannot
    /// escape cleanup.
    #[cfg(unix)]
    group: Option<i32>,
}

impl GroupChild {
    #[cfg(unix)]
    fn adopt(inner: Child) -> Self {
        let group = inner.id().map(|pid| pid as i32).filter(|pid| {
            // Only a group this child leads is ours to signal; never our own.
            // SAFETY: getpgid only inspects a live, unreaped child.
            let pgid = unsafe { libc::getpgid(*pid) };
            pgid == *pid
        });
        Self { inner, group: group.map(|pid| -pid) }
    }

    /// SIGKILL every process in the child's group.
    pub fn kill_group(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            // SAFETY: kill(2) on the private group created for this child.
            unsafe {
                libc::kill(group, libc::SIGKILL);
            }
        }
    }
}

impl std::ops::Deref for GroupChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.inner
    }
}

impl std::ops::DerefMut for GroupChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.inner
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        // kill_on_drop covers the direct child; this covers its descendants.
        self.kill_group();
    }
}

/// Out-of-process guard: a tiny `sh` joined to the child's group that kills
/// the group when this process disappears. PDEATHSIG only signals the direct
/// child, and macOS has no equivalent, so this is what takes down the
/// grandchildren (MCP servers, agent shells) after a SIGKILL or crash.
#[cfg(unix)]
pub(crate) mod watchdog {
    use super::{Command, Stdio};

    /// `$1` = owner pid, `$2` = group id (= leader pid), `$3` = poll seconds.
    /// Exits quietly once the leader is gone while the owner lives; the group
    /// kill on drop covers the rest.
    const SCRIPT: &str = r#"
trap 'kill -s KILL -- -"$2"' USR2
while kill -0 "$1" 2>/dev/null && kill -0 "$2" 2>/dev/null; do
    sleep "$3" &
    wait $!
done
# The owner died (the leader may already be gone via PDEATHSIG): take the group.
kill -0 "$1" 2>/dev/null || kill -s KILL -- -"$2" 2>/dev/null
exit 0
"#;

    pub(crate) fn command(owner: u32, group: i32, poll: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", SCRIPT, "mast-watchdog", owner.to_string().as_str(), group.to_string().as_str(), poll])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Joining the child's group makes the final SIGKILL take us too.
            .process_group(group);
        #[cfg(target_os = "linux")]
        {
            // Instant path: our own death is delivered to the shell as USR2,
            // which its trap turns into the group kill. Polling is the backup.
            // Not TERM: orderly shutdown sends TERM to the whole group and
            // must get its grace period before anything is killed.
            // SAFETY: getpid has no preconditions.
            let parent = unsafe { libc::getpid() };
            // SAFETY: the hook only calls prctl and getppid.
            unsafe {
                command.pre_exec(move || super::set_parent_death_signal(libc::SIGUSR2, parent));
            }
        }
        command
    }

    pub(crate) fn start(group: i32) {
        if group <= 0 {
            return;
        }
        // A failure means the child already exited (no group to join); the
        // kernel-side PDEATHSIG and the drop-time group kill remain.
        match command(std::process::id(), group, "1").spawn() {
            // Dropping the handle hands the shell to tokio's orphan reaper.
            Ok(handle) => drop(handle),
            Err(error) => tracing::debug!(%error, group, "parent-death watchdog not started"),
        }
    }
}

#[cfg(unix)]
pub(crate) fn signal_target(child: &Child) -> Option<i32> {
    let pid = child.id()? as i32;
    // Harness children lead a private group; anything else is signaled by pid.
    // SAFETY: getpgid only inspects the owned, unreaped child.
    Some(if unsafe { libc::getpgid(pid) } == pid {
        -pid
    } else {
        pid
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn child_file_limit_respects_hard_limit() {
        assert_eq!(child_file_limit(256, 1024), 1024);
        assert_eq!(child_file_limit(256, 16384), 8192);
        assert_eq!(child_file_limit(16384, 32768), 16384);
    }

    #[tokio::test]
    async fn child_receives_file_limit_without_changing_parent() {
        let mut before = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) }, 0);
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "ulimit -n"]).stdout(Stdio::piped());
        raise_child_file_limit(&mut command);
        let output = command.output().await.unwrap();
        assert!(output.status.success());
        let actual: libc::rlim_t = String::from_utf8(output.stdout).unwrap().trim().parse().unwrap();
        assert_eq!(actual, child_file_limit(before.rlim_cur, before.rlim_max));
        let mut after = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) }, 0);
        assert_eq!(after.rlim_cur, before.rlim_cur);
    }

    #[tokio::test]
    async fn unix_launch_retains_tokio_types_and_output() {
        let mut command: tokio::process::Command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("--list")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let child: tokio::process::Child = command.spawn().unwrap();
        let result = child.wait_with_output().await.unwrap();
        assert!(result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stdout)
                .contains("unix_launch_retains_tokio_types_and_output")
        );
        let result = command.output().await.unwrap();
        assert!(result.status.success());
        assert!(!result.stdout.is_empty());
    }

    // ---- Death propagation -------------------------------------------------

    use std::time::{Duration, Instant};

    /// `sh` leader that starts one grandchild and prints "leader grandchild".
    const TREE: &str = "sleep 300 & echo \"$$ $!\"; wait";

    fn pids_of(line: &str) -> (i32, i32) {
        let mut parts = line.split_whitespace().map(|p| p.parse::<i32>().unwrap());
        (parts.next().unwrap(), parts.next().unwrap())
    }

    /// Alive means present and not a zombie awaiting an absent reaper.
    fn alive(pid: i32) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    async fn all_gone(pids: &[i32], within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            if pids.iter().all(|pid| !alive(*pid)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn spawn_tree() -> (GroupChild, (i32, i32)) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut command = Command::new("/bin/sh");
        command.args(["-c", TREE]).stdin(Stdio::null()).stdout(Stdio::piped());
        die_with_parent(&mut command);
        let mut child = spawn(&mut command).unwrap();
        let stdout = child.stdout.take().unwrap();
        let line = BufReader::new(stdout).lines().next_line().await.unwrap().unwrap();
        (child, pids_of(&line))
    }

    /// Generous on macOS, where the watchdog polls once a second.
    fn death_deadline() -> Duration {
        if cfg!(target_os = "macos") { Duration::from_secs(5) } else { Duration::from_secs(2) }
    }

    /// Runs only when re-executed by `killing_the_parent_kills_the_whole_tree`:
    /// it plays the Mast process that gets SIGKILLed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "fixture for killing_the_parent_kills_the_whole_tree"]
    async fn death_fixture_parent() {
        if std::env::var_os("MAST_DEATH_FIXTURE").is_none() {
            return;
        }
        let (_child, (leader, grandchild)) = spawn_tree().await;
        println!("TREE {leader} {grandchild}");
        tokio::time::sleep(Duration::from_secs(600)).await;
    }

    #[tokio::test]
    async fn killing_the_parent_kills_the_whole_tree() {
        use std::io::{BufRead, BufReader};
        let mut parent = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process::tests::death_fixture_parent", "--ignored", "--nocapture"])
            .env("MAST_DEATH_FIXTURE", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pids = BufReader::new(parent.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.strip_prefix("TREE ").map(pids_of))
            .expect("fixture did not report its tree");
        let pids = [pids.0, pids.1];
        assert!(pids.iter().all(|pid| alive(*pid)), "tree should be running");

        parent.kill().unwrap(); // SIGKILL: no destructors run.
        parent.wait().unwrap();
        let gone = all_gone(&pids, death_deadline()).await;
        for pid in pids {
            // SAFETY: cleanup of a test-owned pid on failure.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(gone, "leader or grandchild survived the parent's SIGKILL");
    }

    #[tokio::test]
    async fn dropping_the_child_kills_the_whole_group() {
        let (child, (leader, grandchild)) = spawn_tree().await;
        assert!(alive(leader) && alive(grandchild));
        drop(child);
        assert!(all_gone(&[leader, grandchild], Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn watchdog_kills_the_group_of_a_dead_owner() {
        // The polling path (all that macOS has): the owner pid is already gone.
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let dead_owner = gone.id();
        gone.wait().unwrap();

        let mut victim = Command::new("/bin/sh");
        victim.args(["-c", TREE]).stdin(Stdio::null()).stdout(Stdio::piped()).process_group(0);
        let mut victim = victim.spawn().unwrap();
        let group = victim.id().unwrap() as i32;
        use tokio::io::{AsyncBufReadExt, BufReader};
        let line = BufReader::new(victim.stdout.take().unwrap())
            .lines()
            .next_line()
            .await
            .unwrap()
            .unwrap();
        let (leader, grandchild) = pids_of(&line);

        let _watchdog = watchdog::command(dead_owner, group, "1").spawn().unwrap();
        let gone = all_gone(&[leader, grandchild], death_deadline()).await;
        let _ = victim.wait().await;
        assert!(gone, "watchdog left the group of a dead owner running");
    }
}
