//! Single-instance lock — an exclusive OS lock on `{data_dir}/engine.lock`
//! held for the engine's lifetime. Two engines sharing one data dir would race the
//! SQLite snapshots DB and the append-only run journals (WAL + `busy_timeout` guard
//! individual statements, not whole-file ownership), so the second instance must
//! fail fast with a clear error instead of corrupting state.
//!
//! The lock is taken in `EngineCore::assemble_with_identity` BEFORE any store is opened
//! and before the IPC port binds, which also closes the race where a headed app's
//! TCP probe sees no daemon during another instance's startup window.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::Arc;

use crate::EngineError;

/// Held lock on the data dir. Dropping its last engine owner releases the
/// advisory lock. The kernel also releases it once all descriptors close.
#[derive(Debug)]
pub struct InstanceLock {
    _file: Arc<LockedFile>,
}

#[derive(Debug)]
struct LockedFile(File);

impl Drop for LockedFile {
    fn drop(&mut self) {
        // Unlock the open file description when its last engine owner drops.
        // A process between fork and exec may still have inherited the fd.
        loop {
            if unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
            {
                break;
            }
        }
    }
}

impl InstanceLock {
    #[cfg(feature = "ui-driver-hooks")]
    pub(crate) fn clone_for_driver(&self) -> Self {
        Self {
            _file: Arc::clone(&self._file),
        }
    }

    /// Acquire the exclusive lock, non-blocking. Errors with a descriptive
    /// message (including the holder's pid when readable) if another engine
    /// already owns this data dir.
    pub fn acquire(data_dir: &Path) -> Result<Self, EngineError> {
        let path = data_dir.join("engine.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        {
            // A short retry budget allows an engine that is already exiting to
            // finish releasing its lock.
            let mut retries = 40u32; // × 25ms = 1s budget
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    break;
                }
                let errno = std::io::Error::last_os_error();
                match errno.raw_os_error() {
                    Some(libc::EINTR) => continue, // signal-interrupted: retry
                    Some(libc::EWOULDBLOCK) if retries > 0 => {
                        retries -= 1;
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Some(libc::EWOULDBLOCK) => {
                        let holder = std::fs::read_to_string(&path).unwrap_or_default();
                        let holder = holder.trim();
                        return Err(EngineError::Other(format!(
                            "another zeron engine is already running on {} (pid {}); \
                             stop it or use a different data dir (MAST_DATA_DIR)",
                            data_dir.display(),
                            if holder.is_empty() { "unknown" } else { holder },
                        )));
                    }
                    // Anything else (ENOLCK, filesystem without flock, …) is an
                    // environment problem, not a second engine — surface it as-is.
                    _ => return Err(EngineError::Io(errno)),
                }
            }
        }

        // Best-effort pid stamp for the contention error message above.
        {
            let mut file = &file;
            let _ = file.set_len(0);
            let _ = write!(file, "{}", std::process::id());
            let _ = file.flush();
        }
        Ok(Self {
            _file: Arc::new(LockedFile(file)),
        })
    }

    /// Best-effort liveness probe: the pid stamped by the engine currently holding
    /// this data dir's lock, `None` when no engine is running (or the platform
    /// cannot test a lock without taking it). Used by `zeron status` and the
    /// login/logout guards; a single non-blocking try — no retry budget — so a
    /// starting engine's transient fork-window artifacts read as "running", which
    /// is the safe direction for those callers.
    pub fn holder(data_dir: &Path) -> Option<String> {
        let path = data_dir.join("engine.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            // We took it: nothing is running. Closing the fd releases it, but
            // unlock explicitly so the window is as small as possible.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return None;
        }
        let pid = std::fs::read_to_string(&path).unwrap_or_default();
        let pid = pid.trim();
        Some(if pid.is_empty() {
            "unknown".to_string()
        } else {
            pid.to_string()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_probe_reports_pid_without_disturbing_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(InstanceLock::holder(dir.path()), None, "unlocked dir");
        let lock = InstanceLock::acquire(dir.path()).expect("acquire");
        assert_eq!(
            InstanceLock::holder(dir.path()).as_deref(),
            Some(std::process::id().to_string().as_str()),
        );
        // The probe must not have stolen the lock from the holder.
        InstanceLock::acquire(dir.path()).expect_err("still held after probe");
        drop(lock);
        assert_eq!(InstanceLock::holder(dir.path()), None, "released");
    }

    #[test]
    fn second_acquire_fails_while_held_then_succeeds_after_drop() {
        let dir = tempfile::tempdir().unwrap();
        let lock = InstanceLock::acquire(dir.path()).expect("first acquire");
        let err = InstanceLock::acquire(dir.path()).expect_err("second acquire must fail");
        let msg = err.to_string();
        assert!(msg.contains("already running"), "unexpected error: {msg}");
        assert!(
            msg.contains(&std::process::id().to_string()),
            "holder pid missing from error: {msg}"
        );
        // A duplicated fd models a forked child that has yet to exec.
        let inherited_fd = lock._file.0.try_clone().expect("duplicate lock fd");
        drop(lock);
        assert_eq!(
            InstanceLock::holder(dir.path()),
            None,
            "unlocked before exec"
        );
        InstanceLock::acquire(dir.path()).expect("acquire after release");
        drop(inherited_fd);
    }

    #[cfg(feature = "ui-driver-hooks")]
    #[test]
    fn driver_lock_stays_held_until_last_owner_drops() {
        let dir = tempfile::tempdir().unwrap();
        let owner = InstanceLock::acquire(dir.path()).unwrap();
        let core = owner.clone_for_driver();
        drop(core);
        assert!(InstanceLock::holder(dir.path()).is_some());
        drop(owner);
        assert_eq!(InstanceLock::holder(dir.path()), None);
    }
}
