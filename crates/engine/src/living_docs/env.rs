//! The engine's [`RegisterEnv`]: the project's Space for repo files and
//! artifacts, the Work Outline for items, the pinned plan for requirements,
//! and the durable replay ledger for operation ids.

use std::path::Path;
use std::process::Command;

use mast_proto::work_outline::WorkOutlineSnapshot;

use super::register::RegisterEnv;
use super::{ARTIFACT_PREFIX, REPO_PREFIX};
use crate::artifacts::ArtifactsService;
use crate::workspace_host::WorkspaceHost;

pub struct LedgerEnv<'a> {
    pub workspace: &'a WorkspaceHost,
    pub artifacts: &'a ArtifactsService,
    pub snapshot: &'a WorkOutlineSnapshot,
    pub space_id: &'a str,
}

/// The Space of `space_id` when this device owns it; else the error naming
/// the device that hosts the project's ledger.
pub fn require_hosting(workspace: &WorkspaceHost, space_id: &str) -> Result<mast_proto::Space, String> {
    let space = workspace
        .space(space_id)
        .map_err(|e| e.to_string())?
        .ok_or("the Space is not known on this device")?;
    if space.device_id != workspace.device_id() {
        return Err(format!(
            "this project's ledger is hosted on device {}; run this call there",
            space.device_id
        ));
    }
    Ok(space)
}

// NOTE: the hash is `git hash-object` of the working-tree file in the Space
// folder, while the land hook records committed blob hashes. A dirty checkout
// can therefore record a hash that differs from the committed one until the
// next land overwrites it. Harmless today: staleness compares the parent and
// after blobs, not this value.
fn repo_file_hash(root: &Path, rel: &str) -> Result<Option<String>, String> {
    let root = root.canonicalize().map_err(|e| format!("project folder: {e}"))?;
    let Ok(file) = root.join(rel).canonicalize() else {
        return Ok(None);
    };
    if !file.starts_with(&root) || !file.is_file() {
        return Ok(None);
    }
    #[allow(clippy::disallowed_methods)] // pre-existing bare `git` spawn; routing it through the git gate is a behaviour change
    let out = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["hash-object", "--"])
        .arg(&file)
        .output()
        .map_err(|e| format!("git hash-object: {e}"))?;
    if !out.status.success() {
        return Err(format!("git hash-object: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned()))
}

impl RegisterEnv for LedgerEnv<'_> {
    fn doc_hash(&self, _project: &str, doc_id: &str) -> Result<Option<String>, String> {
        if let Some(rel) = doc_id.strip_prefix(REPO_PREFIX) {
            let space = require_hosting(self.workspace, self.space_id)?;
            return repo_file_hash(Path::new(&space.path), rel);
        }
        let Some(id) = doc_id.strip_prefix(ARTIFACT_PREFIX) else {
            return Ok(None);
        };
        Ok(self
            .workspace
            .artifact(id)
            .filter(|a| a.space_id == self.space_id && a.archived_at.is_none())
            .map(|a| a.revisions.first().map(|r| r.hash.clone()).unwrap_or_default()))
    }

    fn plan_req_ids(&self, project: &str) -> Result<Vec<String>, String> {
        self.artifacts.project_plan_req_ids(self.space_id, project)
    }

    fn item_in_project(&self, project: &str, item: &str) -> bool {
        self.snapshot.item(item).is_some() && self.snapshot.is_within(project, item)
    }

    fn replayed(&self, project: &str, operation_id: &str, inputs: &str) -> Result<bool, String> {
        let operation_key = format!("living-doc:op:{project}:{operation_id}");
        if !self.workspace.ledger_holds(&operation_key) {
            return Ok(false);
        }
        if self.workspace.ledger_holds(&input_key(project, operation_id, inputs)) {
            return Ok(true);
        }
        Err("operationId was already used with different inputs".to_owned())
    }

    fn mark_applied(&self, project: &str, operation_id: &str, inputs: &str) -> Result<(), String> {
        let mark = |key: String| self.workspace.ledger_mark(&key).map(|_| ()).map_err(|e| e.to_string());
        mark(input_key(project, operation_id, inputs))?;
        mark(format!("living-doc:op:{project}:{operation_id}"))
    }
}

fn input_key(project: &str, operation_id: &str, inputs: &str) -> String {
    format!("living-doc:in:{project}:{operation_id}:{}", mast_proto::work_outline::derive_id(inputs, "living-doc-inputs"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_host::WorkspaceHostConfig;
    use std::sync::Arc;

    fn host() -> (tempfile::TempDir, WorkspaceHost) {
        let dir = tempfile::tempdir().unwrap();
        let host = WorkspaceHost::open(
            Arc::new(mast_sync::DocsStore::open(dir.path()).unwrap()),
            WorkspaceHostConfig {
                device_id: "dev".into(),
                device_name: "Dev".into(),
                platform: "linux".into(),
                org_id: "org".into(),
                user_id: "user".into(),
                edge: None,
            },
        )
        .unwrap();
        (dir, host)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn require_hosting_names_the_device_that_hosts_the_ledger() {
        let (_dir, host) = host();
        host.create_space("mine", "dev", "/tmp/mine", None, false).unwrap();
        host.create_space("theirs", "other-dev", "/tmp/theirs", None, false).unwrap();
        assert_eq!(require_hosting(&host, "mine").unwrap().id, "mine");
        let remote = require_hosting(&host, "theirs").unwrap_err();
        assert!(remote.contains("hosted on device other-dev"), "{remote}");
        assert!(require_hosting(&host, "nope").unwrap_err().contains("not known"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repo_file_hash_is_its_git_blob_and_never_escapes_the_checkout() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("docs")).unwrap();
        std::fs::write(root.path().join("docs/a.md"), "hello\n").unwrap();
        std::fs::write(outside.path().join("secret.md"), "secret\n").unwrap();
        // `git hash-object` of "hello\n".
        assert_eq!(
            repo_file_hash(root.path(), "docs/a.md").unwrap().as_deref(),
            Some("ce013625030ba8dba906f756967f9e9ca394464a")
        );
        // A missing file and a directory are "no such document", not errors.
        assert_eq!(repo_file_hash(root.path(), "docs/gone.md").unwrap(), None);
        assert_eq!(repo_file_hash(root.path(), "docs").unwrap(), None);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path().join("secret.md"), root.path().join("docs/link.md")).unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("out")).unwrap();
            assert_eq!(repo_file_hash(root.path(), "docs/link.md").unwrap(), None, "a symlinked file");
            assert_eq!(repo_file_hash(root.path(), "out/secret.md").unwrap(), None, "a symlinked directory");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_replay_key_is_per_project_operation_and_inputs() {
        let (_dir, host) = host();
        let artifacts = ArtifactsService::new(host.clone());
        let snapshot = mast_doc::materialize_work_outline("s", &host.work_outline_inputs("s"));
        let env = LedgerEnv { workspace: &host, artifacts: &artifacts, snapshot: &snapshot, space_id: "s" };
        assert!(!env.replayed("p", "op", "in").unwrap());
        env.mark_applied("p", "op", "in").unwrap();
        assert!(env.replayed("p", "op", "in").unwrap());
        assert!(env.replayed("p", "op", "other").unwrap_err().contains("different inputs"));
        assert!(!env.replayed("q", "op", "in").unwrap(), "another project's operation id is its own");
        assert_ne!(input_key("p", "op", "a"), input_key("p", "op", "b"));
    }
}
