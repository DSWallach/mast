use super::*;

/// Canonical (worktree root, git dir) of the checkout containing `path`, read
/// from the `.git` entry nearest `path` without spawning git. `None` means
/// "ask git": nothing found, `GIT_DIR`/`GIT_WORK_TREE` set, `path` inside a git
/// dir, a `.git` that is not a valid git dir, or an unreadable gitdir file.
pub(super) fn checkout_layout_from_fs(path: &Path) -> Option<(PathBuf, PathBuf)> {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
        return None;
    }
    let start = std::fs::canonicalize(path).ok()?;
    if start.components().any(|c| c.as_os_str() == ".git") {
        return None;
    }
    let start = if start.is_dir() { start } else { start.parent()?.to_path_buf() };
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        let git_dir = if meta.is_dir() {
            dot_git
        } else if meta.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
            if target.is_empty() {
                return None;
            }
            let target = Path::new(target);
            if target.is_absolute() { target.to_path_buf() } else { dir.join(target) }
        } else {
            return None;
        };
        let git_dir = std::fs::canonicalize(git_dir).ok()?;
        // Same test git applies before accepting a directory as a git dir.
        if !git_dir.join("HEAD").is_file()
            || (!git_dir.join("objects").is_dir() && !git_dir.join("commondir").is_file()) {
            return None;
        }
        return Some((dir.to_path_buf(), git_dir));
    }
    None
}

/// The shared ("common") git dir of `git_dir`: itself, or what its
/// `commondir` file names (linked worktrees).
pub(super) fn common_git_dir(git_dir: &Path) -> PathBuf {
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) if !text.trim().is_empty() => {
            let common = Path::new(text.trim());
            let common = if common.is_absolute() { common.to_path_buf() } else { git_dir.join(common) };
            std::fs::canonicalize(&common).unwrap_or(common)
        }
        _ => git_dir.to_path_buf(),
    }
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The commit `HEAD` names, read from the ref files without spawning git:
/// a detached object id, or a branch's loose ref, or its packed-refs line.
/// `None` means "ask git" (reftable, symbolic refs other than a branch, a
/// missing ref such as an unborn branch, anything unexpected).
pub(super) fn head_sha_from_fs(path: &Path) -> Option<String> {
    let (_, git_dir) = checkout_layout_from_fs(path)?;
    let common = common_git_dir(&git_dir);
    if common.join("reftable").exists() {
        return None;
    }
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if is_object_id(head) {
        return Some(head.to_ascii_lowercase());
    }
    let reference = head.strip_prefix("ref:")?.trim();
    if !reference.starts_with("refs/heads/") || reference.contains("..") {
        return None;
    }
    if let Ok(loose) = std::fs::read_to_string(common.join(reference)) {
        let loose = loose.trim();
        return is_object_id(loose).then(|| loose.to_ascii_lowercase());
    }
    let packed = std::fs::read_to_string(common.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (sha, name) = line.split_once(' ')?;
        (name.trim() == reference && is_object_id(sha)).then(|| sha.to_ascii_lowercase())
    })
}

/// [`checkout_layout_from_fs`] on the blocking pool, so a wedged mount cannot
/// stall a runtime worker.
pub(super) async fn checkout_layout(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || checkout_layout_from_fs(&path))
        .await
        .ok()
        .flatten()
}

/// Canonical identity shared by every chat operating in this exact worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutIdentity {
    /// `sha256(deviceId ‖ NUL ‖ canonical git dir)` — device-scoped, path-stable.
    pub id: String,
    /// Canonical worktree root (`rev-parse --show-toplevel`, symlinks resolved).
    pub root: PathBuf,
    /// Canonical git dir (worktree-specific for linked worktrees).
    pub git_dir: PathBuf,
}
