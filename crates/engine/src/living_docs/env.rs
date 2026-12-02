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

fn repo_file_hash(root: &Path, rel: &str) -> Result<Option<String>, String> {
    let root = root.canonicalize().map_err(|e| format!("project folder: {e}"))?;
    let Ok(file) = root.join(rel).canonicalize() else {
        return Ok(None);
    };
    if !file.starts_with(&root) || !file.is_file() {
        return Ok(None);
    }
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
