//! Store each role change and its hand-off receipt in one atomic replacement.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RoleSnapshot<T, R> {
    roles: T,
    completed_handoffs: R,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
}

/// A role file and the hand-offs it has completed.
///
/// A file that exists but cannot be read (an I/O error, or JSON that does
/// not parse) sets `load_failed`. Until a user write, every other save is a
/// successful no-op, so an automatic save never replaces the user's file
/// with the empty state loaded in its place. The first user write copies the
/// file to `<name>.corrupt` and then writes normally.
#[derive(Default)]
pub(crate) struct HandoffRoleFile {
    path: Option<PathBuf>,
    completed: HashSet<String>,
    load_failed: bool,
}

impl HandoffRoleFile {
    pub(crate) fn load<T: DeserializeOwned>(&mut self, path: PathBuf) -> Option<T> {
        self.load_with_generation(path).map(|(roles, _)| roles)
    }

    pub(crate) fn load_with_generation<T: DeserializeOwned>(&mut self, path: PathBuf) -> Option<(T, Option<String>)> {
        let bytes = self.read(path).ok()??;
        if let Ok(snapshot) = serde_json::from_slice::<RoleSnapshot<T, HashSet<String>>>(&bytes) {
            self.completed = snapshot.completed_handoffs;
            Some((snapshot.roles, snapshot.generation))
        } else if let Ok(roles) = serde_json::from_slice(&bytes) {
            // Earlier files contain just the grants or assistant designation.
            Some((roles, None))
        } else {
            self.mark_load_failed();
            None
        }
    }

    /// Open `path`: `Ok(None)` when it does not exist yet. Any other read
    /// error sets the load guard.
    pub(crate) fn read(&mut self, path: PathBuf) -> io::Result<Option<Vec<u8>>> {
        let read = std::fs::read(&path);
        self.completed.clear();
        self.load_failed = false;
        match read {
            Ok(bytes) => {
                self.path = Some(path);
                Ok(Some(bytes))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.path = Some(path);
                Ok(None)
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "role file is unreadable; keeping it until a user change");
                self.path = Some(path);
                self.load_failed = true;
                Err(error)
            }
        }
    }

    /// The file's contents did not parse: keep it until a user write.
    pub(crate) fn mark_load_failed(&mut self) {
        if let Some(path) = &self.path {
            tracing::warn!(path = %path.display(), "role file does not parse; keeping it until a user change");
        }
        self.completed.clear();
        self.load_failed = true;
    }

    pub(crate) fn load_failed(&self) -> bool {
        self.load_failed
    }

    pub(crate) fn set_completed(&mut self, completed: HashSet<String>) {
        self.completed = completed;
    }

    pub(crate) fn completed(&self) -> &HashSet<String> {
        &self.completed
    }

    /// Before a user write: copy an unreadable file to `<name>.corrupt`
    /// (once) and lift the guard so the write goes ahead.
    pub(crate) fn prepare_user_write(&mut self) -> io::Result<()> {
        if !self.load_failed {
            return Ok(());
        }
        if let Some(path) = &self.path {
            let mut name = path.file_name().unwrap_or_default().to_os_string();
            name.push(".corrupt");
            match std::fs::copy(path, path.with_file_name(name)) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        self.load_failed = false;
        Ok(())
    }

    /// A user write of `value`: see [`Self::prepare_user_write`]. If the
    /// write then fails, the guard comes back, so a later automatic save
    /// still cannot replace the unreadable file.
    pub(crate) fn write_user(&mut self, value: &impl Serialize) -> io::Result<()> {
        let guarded = self.load_failed;
        self.prepare_user_write()?;
        let written = self.write(value);
        if written.is_err() {
            self.load_failed = guarded;
        }
        written
    }

    /// Write `value` to the file. A no-op while the load guard is set.
    pub(crate) fn write(&self, value: &impl Serialize) -> io::Result<()> {
        match &self.path {
            Some(path) if !self.load_failed => write_json(path, value),
            _ => Ok(()),
        }
    }

    pub(crate) fn contains(&self, successor: &str) -> bool {
        self.completed.contains(successor)
    }

    pub(crate) fn save(&self, roles: impl Serialize) -> io::Result<()> {
        self.save_with_generation(roles, None)
    }

    /// A save the user asked for: see [`Self::prepare_user_write`].
    pub(crate) fn save_user(&mut self, roles: impl Serialize) -> io::Result<()> {
        let guarded = self.load_failed;
        self.prepare_user_write()?;
        let saved = self.save(roles);
        if saved.is_err() {
            self.load_failed = guarded;
        }
        saved
    }

    pub(crate) fn save_with_generation(&self, roles: impl Serialize, generation: Option<&str>) -> io::Result<()> {
        let Some(path) = self.path.as_ref().filter(|_| !self.load_failed) else {
            return Ok(());
        };
        write_json(
            path,
            &RoleSnapshot {
                roles,
                completed_handoffs: &self.completed,
                generation: generation.map(str::to_owned),
            },
        )
    }

    /// The caller updates its in-memory role only after this write succeeds.
    pub(crate) fn complete(&mut self, successor: &str, roles: impl Serialize) -> io::Result<()> {
        self.complete_with_generation(successor, roles, None)
    }

    pub(crate) fn complete_with_generation(&mut self, successor: &str, roles: impl Serialize, generation: Option<&str>) -> io::Result<()> {
        if self.load_failed {
            // Nothing can be saved without overwriting the unreadable file:
            // the hand-off goes ahead and moves no role.
            return Ok(());
        }
        self.completed.insert(successor.to_owned());
        if let Err(error) = self.save_with_generation(roles, generation) {
            self.completed.remove(successor);
            return Err(error);
        }
        Ok(())
    }
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut staged, value).map_err(io::Error::other)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_grant_store_round_trips_without_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let mut store = HandoffRoleFile::default();
        assert!(store.load::<Vec<String>>(path.clone()).is_none());
        store.complete("successor", vec!["grant".to_owned()]).unwrap();
        let mut reopened = HandoffRoleFile::default();
        assert_eq!(reopened.load::<Vec<String>>(path).unwrap(), vec!["grant"]);
        assert!(reopened.contains("successor"));
    }

    #[test]
    fn an_unparsable_grant_file_is_kept_until_a_user_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let mut store = HandoffRoleFile::default();
        assert!(store.load::<Vec<String>>(path.clone()).is_none());
        assert!(store.load_failed());
        store.save(vec!["automatic".to_owned()]).unwrap();
        store.complete("successor", Vec::<String>::new()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        store.save_user(vec!["grant".to_owned()]).unwrap();
        assert_eq!(std::fs::read(dir.path().join("grants.json.corrupt")).unwrap(), b"{ not json");
        let mut reopened = HandoffRoleFile::default();
        assert_eq!(reopened.load::<Vec<String>>(path).unwrap(), vec!["grant"]);
    }

    #[test]
    fn a_missing_file_is_not_a_failed_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = HandoffRoleFile::default();
        assert!(store.load::<Vec<String>>(dir.path().join("grants.json")).is_none());
        assert!(!store.load_failed());
    }
}
