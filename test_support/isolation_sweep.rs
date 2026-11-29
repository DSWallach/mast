//! Best-effort Linux cleanup for test processes that did not exit normally.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STALE_AFTER: Duration = Duration::from_secs(60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);
const SWEEP_TIME: Duration = Duration::from_millis(150);
const SWEEP_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 64;
// Linux O_PATH opens a path reference without opening the underlying device or FIFO.
const O_PATH: i32 = 0o10000000;
const ESRCH: i32 = 3;

unsafe extern "C" {
    fn geteuid() -> u32;
    fn kill(pid: i32, signal: i32) -> i32;
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn mount_id(file: &File) -> Option<u64> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))?
        .trim()
        .parse()
        .ok()
}

/// Pin the inspected directory before using it as a parent for further lookups.
/// A symlink or replacement directory cannot redirect those lookups.
fn pin_dir(path: &Path, expected: &Metadata) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH)
        .open(path)?;
    let actual = file.metadata()?;
    if !actual.is_dir()
        || (actual.dev(), actual.ino(), actual.uid(), actual.mode())
            != (
                expected.dev(),
                expected.ino(),
                expected.uid(),
                expected.mode(),
            )
    {
        return Err(io::Error::other("sweep directory changed"));
    }
    Ok(file)
}

fn parse(name: &str) -> Option<(i32, u128)> {
    let rest = name
        .strip_prefix("mast-test-home-")
        .or_else(|| name.strip_prefix("mast-test-tmp-"))?;
    let (pid, nanos) = rest.split_once('-')?;
    if !pid.bytes().all(|b| b.is_ascii_digit()) || !nanos.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid = pid.parse().ok()?;
    (pid > 0).then_some((pid, nanos.parse().ok()?))
}

fn owner_is_gone(pid: i32) -> bool {
    if pid as u32 == std::process::id() {
        return false;
    }
    // SAFETY: Positive pid and signal 0 only check existence. Keep the directory
    // on permission errors as well as success, including when /proc hides other users.
    unsafe { kill(pid, 0) == -1 && io::Error::last_os_error().raw_os_error() == Some(ESRCH) }
}

fn old_enough(meta: &Metadata, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age >= STALE_AFTER)
}

fn owned_dir(meta: &Metadata, uid: u32) -> bool {
    meta.is_dir() && meta.uid() == uid && meta.mode() & 0o022 == 0
}

struct Budget {
    deadline: Instant,
    remaining: usize,
}

impl Budget {
    fn take(&mut self) -> bool {
        if self.remaining == 0 || Instant::now() >= self.deadline {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// Walk only owner-controlled directories, unlinking symlinks as leaves. Check
/// the budget inside large trees too. An individual filesystem call can still
/// block. Removing some children can refresh the mtime of a partially swept tree.
fn remove_tree(
    path: &Path,
    meta: &Metadata,
    uid: u32,
    mount: u64,
    depth: usize,
    budget: &mut Budget,
) {
    if depth == MAX_DEPTH || !budget.take() || !owned_dir(meta, uid) {
        return;
    }
    let Ok(dir) = pin_dir(path, meta) else { return };
    if depth == 0
        && !dir.metadata().is_ok_and(|current| {
            (current.mtime(), current.mtime_nsec()) == (meta.mtime(), meta.mtime_nsec())
        })
    {
        return;
    }
    // A bind mount can have the same device and point outside the stale tree.
    if mount_id(&dir) != Some(mount) {
        return;
    }
    let Ok(mut entries) = fs::read_dir(fd_path(&dir)) else {
        return;
    };
    while budget.take() {
        let Some(entry) = entries.next() else {
            let unchanged = fs::symlink_metadata(path).is_ok_and(|current| {
                owned_dir(&current, uid)
                    && (current.dev(), current.ino()) == (meta.dev(), meta.ino())
            });
            if unchanged && budget.take() {
                let _ = fs::remove_dir(path);
            }
            return;
        };
        let Ok(entry) = entry else { return };
        let Ok(child) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if child.is_dir() {
            remove_tree(&entry.path(), &child, uid, mount, depth + 1, budget);
        } else if child.uid() == uid && budget.take() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Obtain an advisory lock on the coordination directory itself. Its persistent
/// inode is shared by all sweepers, and the OS releases admission on crash.
pub(crate) fn sweep_stale(root: &Path) {
    sweep_with_limit(root, SWEEP_ENTRIES);
}

pub(crate) fn supported() -> bool {
    fs::read_link("/proc/self").ok().as_deref() == Some(Path::new(&std::process::id().to_string()))
}

pub(crate) fn sweep_with_limit(root: &Path, max_entries: usize) {
    if !supported() {
        return;
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { geteuid() };
    let Ok(meta) = fs::symlink_metadata(root) else {
        return;
    };
    // Trust an owner-controlled fixture root, or a trusted sticky directory
    // such as /tmp where other users cannot replace entries owned by this uid.
    if !owned_dir(&meta, uid) && !(meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o1000 != 0) {
        return;
    }
    let Ok(root_fd) = pin_dir(root, &meta) else {
        return;
    };
    let Some(mount) = mount_id(&root_fd) else {
        return;
    };
    let root = fd_path(&root_fd);
    let control = root.join(format!("mast-test-sweep-private-{uid}"));
    let _ = super::create_private_dir(&control);
    let Ok(meta) = fs::symlink_metadata(&control) else {
        return;
    };
    if !owned_dir(&meta, uid) || meta.mode() & 0o777 != 0o700 {
        return;
    }
    let Ok(control) = pin_dir(&control, &meta) else {
        return;
    };
    if mount_id(&control) != Some(mount) {
        return;
    }
    let Ok(lock) = File::open(fd_path(&control)) else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }

    // Only inspect the stamp's metadata. Never open or truncate an existing
    // path. Keep the lock for admission, scanning and stamp publication.
    let stamp = fd_path(&lock).join("last-completed");
    let had_stamp = match fs::symlink_metadata(&stamp) {
        Ok(meta)
            if meta.is_file()
                && meta.uid() == uid
                && meta.mode() & 0o777 == 0o600
                && meta.nlink() == 1 =>
        {
            let Some(age) = meta.modified().ok().and_then(|time| time.elapsed().ok()) else {
                return;
            };
            if age < SWEEP_INTERVAL {
                return;
            }
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        _ => return,
    };

    let mut budget = Budget {
        deadline: Instant::now() + SWEEP_TIME,
        remaining: max_entries,
    };
    let now = SystemTime::now();
    let Ok(epoch) = now.duration_since(UNIX_EPOCH) else {
        return;
    };
    let Ok(mut entries) = fs::read_dir(&root) else {
        return;
    };
    while budget.take() {
        let Some(entry) = entries.next() else {
            if !had_stamp || fs::remove_file(&stamp).is_ok() {
                let _ = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(stamp);
            }
            return;
        };
        let Ok(entry) = entry else { return };
        let Some((pid, nanos)) = entry.file_name().to_str().and_then(parse) else {
            continue;
        };
        if epoch.as_nanos().saturating_sub(nanos) < STALE_AFTER.as_nanos() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if owned_dir(&meta, uid) && old_enough(&meta, now) && owner_is_gone(pid) {
            remove_tree(&path, &meta, uid, mount, 0, &mut budget);
        }
    }
}
