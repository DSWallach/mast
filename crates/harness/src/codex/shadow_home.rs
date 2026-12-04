//! A Mast-owned shadow `CODEX_HOME` that hides the account home's agents file
//! (D-90). Codex 0.169 reads `$CODEX_HOME/AGENTS.override.md`, else
//! `$CODEX_HOME/AGENTS.md`, and no config key or flag turns that off
//! (`project_doc_max_bytes` covers project files only; F-13). So a run whose
//! home has one gets `CODEX_HOME` pointed at a Mast-owned directory that
//! symlinks every entry of the real home except those two files.
//!
//! Codex writes through the links: `auth.json` is opened in place, `sessions/`
//! and the other directories are links, and SQLite resolves a linked database
//! to its real path, so its WAL and SHM files stay beside the real database
//! (checked live on 0.169). Auth, config, sessions, thread resume and rollout
//! history therefore stay in the real home. Mast never writes into the real
//! home itself.
//!
//! An entry Codex creates that the real home did not have when the run
//! started lands in the shadow and stays there; it is kept, never deleted, and
//! a later real entry of the same name does not replace it. A home keeps its
//! shadow once it has one, so a thread started through the shadow always
//! resumes through it.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// The agents files Codex reads from its home, in its order.
pub(super) const HOME_AGENTS_FILES: [&str; 2] = ["AGENTS.override.md", "AGENTS.md"];

fn is_agents_file(name: &OsStr) -> bool {
    HOME_AGENTS_FILES.iter().any(|file| name == OsStr::new(file))
}

/// The account home's agents file Codex would deliver, if any: the first
/// non-empty one of [`HOME_AGENTS_FILES`] (Codex skips an empty one).
pub(super) fn home_agents_file(codex_home: &Path) -> Option<PathBuf> {
    HOME_AGENTS_FILES
        .into_iter()
        .map(|name| codex_home.join(name))
        .find(|path| std::fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty()))
}

/// Where shadows live: `$MAST_DATA_DIR/codex-homes`, else `~/.mast/codex-homes`.
pub(super) fn default_root() -> Option<PathBuf> {
    root_with(&|key| mast_proto::env::var_os(key))
}

fn root_with(env: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let value = |key| env(key).filter(|value| !value.is_empty()).map(PathBuf::from);
    value("MAST_DATA_DIR")
        .map(|dir| dir.join("codex-homes"))
        .or_else(|| value("HOME").map(|home| home.join(".mast").join("codex-homes")))
}

/// The shadow directory for `real` under `root`: one per real home.
pub(super) fn shadow_dir(root: &Path, real: &Path) -> PathBuf {
    use sha2::Digest as _;
    let real = std::fs::canonicalize(real).unwrap_or_else(|_| real.to_path_buf());
    let digest = sha2::Sha256::digest(real.as_os_str().as_encoded_bytes());
    let hex: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    root.join(hex)
}

/// The `CODEX_HOME` a non-title run should use instead of `real`, if any.
/// `None` means run against `real` unchanged: it has no agents file and no
/// shadow yet, or the shadow could not be prepared (logged; Codex then still
/// delivers the file, as before).
pub(super) fn prepare(real: &Path, root: &Path) -> Option<PathBuf> {
    let shadow = shadow_dir(root, real);
    if home_agents_file(real).is_none() && !shadow.is_dir() {
        return None;
    }
    match sync(real, &shadow) {
        Ok(()) => Some(shadow),
        Err(error) => {
            tracing::warn!(
                real = %real.display(),
                shadow = %shadow.display(),
                %error,
                "could not prepare the shadow Codex home; Codex will still read the home agents file (D-90)"
            );
            None
        }
    }
}

#[cfg(unix)]
fn sync(real: &Path, shadow: &Path) -> io::Result<()> {
    std::fs::create_dir_all(shadow)?;
    let real_entries: Vec<OsString> = match std::fs::read_dir(real) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    // Drop links that no longer match the real home, and any agents file.
    for entry in std::fs::read_dir(shadow)? {
        let entry = entry?;
        let name = entry.file_name();
        let path = entry.path();
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        let stale_link = kind.is_symlink()
            && (!real_entries.contains(&name)
                || std::fs::read_link(&path).ok().as_deref() != Some(real.join(&name).as_path()));
        if (is_agents_file(&name) && !kind.is_dir()) || stale_link {
            remove_if_present(&path)?;
        }
    }
    for name in real_entries.iter().filter(|name| !is_agents_file(name)) {
        let link = shadow.join(name);
        match std::fs::symlink_metadata(&link) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::os::unix::fs::symlink(real.join(name), &link) {
                    // A concurrent launch linked it first.
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                    _ => {}
                }
            }
            Err(error) => return Err(error),
            Ok(meta) if !meta.file_type().is_symlink() => tracing::debug!(
                entry = %link.display(),
                "shadow Codex home keeps its own entry over the real home's"
            ),
            Ok(_) => {}
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync(_real: &Path, _shadow: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "shadow Codex homes need symlinks"))
}

#[cfg(unix)]
fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn native_agent_files_shadow_root_follows_the_mast_data_dir() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| OsString::from(v))
        };
        assert_eq!(
            root_with(&env(&[("MAST_DATA_DIR", "/data"), ("HOME", "/h")])),
            Some(PathBuf::from("/data/codex-homes"))
        );
        assert_eq!(root_with(&env(&[("HOME", "/h")])), Some(PathBuf::from("/h/.mast/codex-homes")));
        assert_eq!(root_with(&env(&[])), None);
    }

    #[test]
    fn native_agent_files_home_without_agents_file_gets_no_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("auth.json"), "{}").unwrap();
        std::fs::write(real.join("AGENTS.md"), "  \n").unwrap();
        let root = dir.path().join("shadows");
        assert_eq!(prepare(&real, &root), None);
        assert!(!root.exists(), "nothing is created for a home with no agents file");
    }

    #[test]
    fn native_agent_files_shadow_links_everything_but_the_agents_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("home");
        std::fs::create_dir_all(real.join("sessions")).unwrap();
        std::fs::write(real.join("auth.json"), "{\"a\":1}").unwrap();
        std::fs::write(real.join("config.toml"), "model = \"x\"\n").unwrap();
        std::fs::write(real.join("AGENTS.md"), "home rules").unwrap();
        std::fs::write(real.join("AGENTS.override.md"), "").unwrap();
        let before = names(&real);
        let root = dir.path().join("shadows");

        let shadow = prepare(&real, &root).expect("a home with an agents file is shadowed");
        assert_eq!(names(&shadow), ["auth.json", "config.toml", "sessions"]);
        for name in ["auth.json", "config.toml", "sessions"] {
            assert_eq!(std::fs::read_link(shadow.join(name)).unwrap(), real.join(name));
        }
        // Writes through the links land in the real home.
        std::fs::write(shadow.join("sessions/rollout-th-1.jsonl"), "{}").unwrap();
        assert!(real.join("sessions/rollout-th-1.jsonl").is_file());
        assert_eq!(names(&real), before, "the real home's entries are untouched");
        assert_eq!(std::fs::read_to_string(real.join("AGENTS.md")).unwrap(), "home rules");

        // A shadow-owned entry survives; stale links go; new real entries link.
        std::fs::write(shadow.join("thread_history_1.sqlite"), "own").unwrap();
        std::fs::remove_file(real.join("config.toml")).unwrap();
        std::fs::write(real.join("models_cache.json"), "[]").unwrap();
        std::fs::write(real.join("thread_history_1.sqlite"), "real").unwrap();
        std::fs::write(shadow.join("AGENTS.md"), "planted").unwrap();
        assert_eq!(prepare(&real, &root), Some(shadow.clone()));
        assert_eq!(
            names(&shadow),
            ["auth.json", "models_cache.json", "sessions", "thread_history_1.sqlite"]
        );
        assert_eq!(std::fs::read_to_string(shadow.join("thread_history_1.sqlite")).unwrap(), "own");

        // Once shadowed, a home stays shadowed after its agents file goes.
        std::fs::remove_file(real.join("AGENTS.md")).unwrap();
        assert_eq!(prepare(&real, &root), Some(shadow));
    }
}
