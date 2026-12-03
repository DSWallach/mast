//! The engine-side ledger: one JSON file under the profile's data directory,
//! holding every project's rows, exempt receipts and drift findings.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use mast_proto::project_document_inventory::LivingDocEvent;

use super::{
    ARTIFACT_PREFIX, DocDeltaRef, DocDriftStatus, DocStatusChange, DriftFinding, DriftKind,
    FILE_PREFIX, KnownSymbols, LivingDocClass, LivingDocRow, RepoTree, check_markdown, repo_path,
    staleness::apply_land,
};

/// File name inside the directory given to [`LivingDocStore::open`].
pub const STORE_FILE: &str = "living-docs.json";

/// A declaration that `commit` needs no update to `doc_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExemptReceipt {
    pub doc_id: String,
    pub commit: String,
    pub reason: String,
}

/// One project's living documents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectLedger {
    pub rows: Vec<LivingDocRow>,
    pub exempt_receipts: Vec<ExemptReceipt>,
    /// What the last structural check found, by `doc_id`.
    pub findings: BTreeMap<String, Vec<DriftFinding>>,
    /// Recently applied lands, oldest first.
    pub landed_commits: Vec<String>,
    /// `rule_id`s the dreaming pass already proposed, so none is proposed twice.
    pub proposed_rules: Vec<String>,
    /// What the last dreaming pass did, for the hand-off.
    pub last_dream: Option<super::dreaming::DreamRecord>,
    /// Each row's history, newest last, bounded (see [`super::history`]).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub history: BTreeMap<String, Vec<LivingDocEvent>>,
    /// The commit the last structural drift check read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drift_checked_commit: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LedgerFile {
    projects: BTreeMap<String, ProjectLedger>,
}

/// Decode the file. The wire row enums are strict, so a value written by a
/// newer engine is replaced first, as is `null` or a non-string: such a status reads as pending review
/// (never fresh) and an unknown class as an item doc.
fn parse(bytes: &[u8]) -> serde_json::Result<LedgerFile> {
    let mut file: Value = serde_json::from_slice(bytes)?;
    let rows = file
        .get_mut("projects")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|projects| projects.values_mut())
        .filter_map(|ledger| ledger.get_mut("rows")?.as_array_mut())
        .flatten();
    for row in rows {
        replace_unknown::<LivingDocClass>(row, "class", LivingDocClass::Item)?;
        replace_unknown::<DocDriftStatus>(row, "driftStatus", DocDriftStatus::PendingReview)?;
    }
    serde_json::from_value(file)
}

fn replace_unknown<T: Serialize + DeserializeOwned>(
    row: &mut Value,
    key: &str,
    fallback: T,
) -> serde_json::Result<()> {
    if let Some(value) = row.get_mut(key)
        && T::deserialize(&*value).is_err()
    {
        *value = serde_json::to_value(fallback)?;
    }
    Ok(())
}

/// The persisted ledgers. Every change is written before it is visible, so a
/// failed write leaves both the file and memory as they were. One engine owns
/// the file.
pub struct LivingDocStore {
    path: PathBuf,
    state: Mutex<LedgerFile>,
    /// (project, landed commit) of lands whose document debt is not recorded
    /// yet. In memory only: the merge queue keeps the durable copy and
    /// rebuilds this on startup. The completion gate refuses while any is set.
    pending_applies: Mutex<std::collections::BTreeSet<(String, String)>>,
    /// Pending lands whose apply failed, with the error; retried with backoff.
    failed_applies: Mutex<BTreeMap<(String, String), String>>,
    /// Failed lands a Manager or admin exempted: the worker drops them
    /// without applying and releases the lands held behind them.
    released_applies: Mutex<std::collections::BTreeSet<(String, String)>>,
}

impl LivingDocStore {
    /// Note a land whose rows are not applied yet. Cheap: no git, no file.
    pub fn mark_apply_pending(&self, project: &str, landed: &str) {
        self.pending_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((project.to_owned(), landed.to_owned()));
    }

    pub fn clear_apply_pending(&self, project: &str, landed: &str) {
        self.pending_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(project.to_owned(), landed.to_owned()));
    }

    /// Note that applying a pending land failed (it stays pending).
    pub fn mark_apply_failed(&self, project: &str, landed: &str, error: &str) {
        self.failed_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((project.to_owned(), landed.to_owned()), error.to_owned());
    }

    pub fn clear_apply_failed(&self, project: &str, landed: &str) {
        self.failed_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(project.to_owned(), landed.to_owned()));
    }

    /// The pending lands of `project` whose apply failed, oldest commit id first.
    pub fn apply_failed(&self, project: &str) -> Vec<String> {
        self.failed_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .filter(|(p, _)| p == project)
            .map(|(_, sha)| sha.clone())
            .collect()
    }

    /// The way out of a failed apply: release the failed land `commit` names
    /// (the full id, or a prefix of at least 7 characters), so the worker
    /// drops it without applying and releases the lands held behind it.
    /// Returns the released commit, or `None` when no failed land matches.
    pub fn release_failed_apply(&self, project: &str, commit: &str) -> Option<String> {
        let commit = commit.trim();
        let failed = self.failed_applies.lock().unwrap_or_else(PoisonError::into_inner);
        let sha = failed
            .keys()
            .find(|(p, sha)| p == project && (sha == commit || commit.len() >= 7 && sha.starts_with(commit)))
            .map(|(_, sha)| sha.clone())?;
        drop(failed);
        self.released_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((project.to_owned(), sha.clone()));
        Some(sha)
    }

    /// Whether `landed` was released; takes the release.
    pub fn take_release(&self, project: &str, landed: &str) -> bool {
        self.released_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(project.to_owned(), landed.to_owned()))
    }

    /// The commits landed in `project` whose document debt is still being worked out.
    pub fn apply_pending(&self, project: &str) -> Vec<String> {
        self.pending_applies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(p, _)| p == project)
            .map(|(_, sha)| sha.clone())
            .collect()
    }

    /// Load `dir/living-docs.json`; a missing file is an empty ledger. A file
    /// that cannot be read or parsed is an error, and is left in place.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let path = dir.join(STORE_FILE);
        let state = match std::fs::read(&path) {
            Ok(bytes) => parse(&bytes)
                .map_err(|error| format!("living docs ledger {}: {error}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerFile::default(),
            Err(error) => return Err(format!("living docs ledger {}: {error}", path.display())),
        };
        Ok(Self {
            path,
            state: Mutex::new(state),
            pending_applies: Mutex::default(),
            failed_applies: Mutex::default(),
            released_applies: Mutex::default(),
        })
    }

    /// A copy of one project's ledger (empty when it has none).
    pub fn ledger(&self, project: &str) -> ProjectLedger {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.projects.get(project).cloned().unwrap_or_default()
    }

    /// Change one project's ledger and persist it. What changed is appended
    /// to the rows' history in the same write.
    pub fn update<T>(
        &self,
        project: &str,
        change: impl FnOnce(&mut ProjectLedger) -> T,
    ) -> Result<T, String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let before = state.projects.get(project).cloned().unwrap_or_default();
        let mut ledger = before.clone();
        let result = change(&mut ledger);
        if ledger != before {
            super::history::record(&before, &mut ledger, super::history::now_ms());
            let mut next = state.clone();
            next.projects.insert(project.to_owned(), ledger);
            self.write(&next)?;
            *state = next;
        }
        Ok(result)
    }

    /// The entry point for a land step: apply the landed commit to the
    /// project's rows. [`apply_land`] states what the arguments must hold.
    /// Record any exempt receipt for the commit before calling this. The
    /// lookups run under the store lock and must not call back in.
    pub fn on_landed(
        &self,
        project: &str,
        commit_sha: &str,
        changed_paths: &[String],
        parent_hash_of: impl Fn(&str) -> Result<Option<String>, String>,
        blob_hash_of: impl Fn(&str) -> Result<Option<String>, String>,
    ) -> Result<Vec<DocStatusChange>, String> {
        self.update(project, |ledger| {
            apply_land(
                ledger,
                commit_sha,
                changed_paths,
                parent_hash_of,
                blob_hash_of,
            )
        })?
    }

    /// Call when an artifact gets a new revision. A hash that differs from the
    /// recorded one updates the document **now**: it clears the debt owed so
    /// far, and later lands can owe it again. An untracked artifact, or the
    /// same hash again, changes nothing.
    pub fn on_artifact_published(
        &self,
        project: &str,
        doc_id: &str,
        hash: &str,
    ) -> Result<Option<DocStatusChange>, String> {
        if !doc_id.starts_with(ARTIFACT_PREFIX) || hash.is_empty() {
            return Err("a publication needs an artifact: document and its hash".to_owned());
        }
        self.update(project, |ledger| {
            let row = ledger
                .rows
                .iter_mut()
                .find(|row| row.doc_id == doc_id && row.current_hash != hash)?;
            let from = row.drift_status;
            row.current_hash = hash.to_owned();
            row.owed_since_commit = None;
            row.drift_status = DocDriftStatus::Fresh;
            ledger.findings.remove(doc_id);
            (from != DocDriftStatus::Fresh).then(|| DocStatusChange {
                doc_id: doc_id.to_owned(),
                from,
                to: DocDriftStatus::Fresh,
                commit: String::new(),
            })
        })
    }

    /// [`Self::on_artifact_published`] for every project that tracks
    /// `artifact:<artifact_id>`: a publication does not know its project.
    /// Returns the changes made; the first failed write stops the rest.
    pub fn on_artifact_revision(
        &self,
        artifact_id: &str,
        hash: &str,
    ) -> Result<Vec<DocStatusChange>, String> {
        let doc_id = format!("{ARTIFACT_PREFIX}{artifact_id}");
        let projects: Vec<String> = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .projects
                .iter()
                .filter(|(_, ledger)| ledger.rows.iter().any(|row| row.doc_id == doc_id))
                .map(|(project, _)| project.clone())
                .collect()
        };
        let mut changes = Vec::new();
        for project in projects {
            changes.extend(self.on_artifact_published(&project, &doc_id, hash)?);
        }
        Ok(changes)
    }

    /// Record that `commit` (the SHA that lands, not the one a worker tested)
    /// needs no update to the tracked document `doc_id`. Returns whether the
    /// receipt can still apply: `false` means that commit already landed, and
    /// any debt it created stays. A receipt never clears earlier debt.
    pub fn record_exempt(
        &self,
        project: &str,
        doc_id: &str,
        commit: &str,
        reason: &str,
    ) -> Result<bool, String> {
        let reason = reason.trim();
        if commit.is_empty() || reason.is_empty() {
            return Err("an exempt receipt needs a commit and a reason".to_owned());
        }
        self.update(project, |ledger| {
            if !ledger.rows.iter().any(|row| row.doc_id == doc_id) {
                return Err(format!("no tracked document {doc_id}"));
            }
            let receipt = ExemptReceipt {
                doc_id: doc_id.to_owned(),
                commit: commit.to_owned(),
                reason: reason.to_owned(),
            };
            match ledger
                .exempt_receipts
                .iter_mut()
                .find(|existing| existing.doc_id == doc_id && existing.commit == commit)
            {
                Some(existing) => *existing = receipt,
                None => ledger.exempt_receipts.push(receipt),
            }
            Ok(!ledger.landed_commits.iter().any(|landed| landed == commit))
        })?
    }

    /// Record that a retired directive leaves `doc_id` holding stale text:
    /// one delta per `key`, so repeating the call (a retry, a distinct
    /// operation id, another trigger) changes nothing. An untracked document
    /// gets a row; a tracked one keeps its status and class. Returns whether
    /// anything changed.
    pub fn owe_update(
        &self,
        project: &str,
        doc_id: &str,
        owner_scope_item_id: &str,
        key: &str,
        summary: &str,
    ) -> Result<bool, String> {
        self.owe_update_at(project, doc_id, owner_scope_item_id, key, summary, None)
    }

    /// [`Self::owe_update`], noting the 1-based `line` where the stale text
    /// was found. `None` (the document could not be read) keeps any line
    /// recorded earlier.
    pub fn owe_update_at(
        &self,
        project: &str,
        doc_id: &str,
        owner_scope_item_id: &str,
        key: &str,
        summary: &str,
        line: Option<u32>,
    ) -> Result<bool, String> {
        if doc_id.is_empty() || key.is_empty() {
            return Err("an owed update needs a document and a key".to_owned());
        }
        self.update(project, |ledger| {
            if !ledger.rows.iter().any(|row| row.doc_id == doc_id) {
                ledger.rows.push(LivingDocRow {
                    doc_id: doc_id.to_owned(),
                    owner_scope_item_id: owner_scope_item_id.to_owned(),
                    ..LivingDocRow::default()
                });
            }
            let Some(row) = ledger.rows.iter_mut().find(|row| row.doc_id == doc_id) else {
                return false;
            };
            match row.pending_deltas.iter_mut().find(|delta| delta.key == key) {
                Some(existing) => {
                    let line = line.or(existing.line);
                    let changed = existing.summary != summary || existing.line != line;
                    existing.summary = summary.to_owned();
                    existing.line = line;
                    changed
                }
                None => {
                    row.pending_deltas.push(DocDeltaRef {
                        work_item_id: owner_scope_item_id.to_owned(),
                        summary: summary.to_owned(),
                        key: key.to_owned(),
                        line,
                    });
                    true
                }
            }
        })
    }

    /// Remove the delta `key` from `doc_id` (the document was updated, the
    /// supersession was reversed, or the user dismissed it). A row that only
    /// existed to carry deltas goes with its last one. Returns whether a delta
    /// was removed.
    pub fn clear_delta(&self, project: &str, doc_id: &str, key: &str) -> Result<bool, String> {
        self.update(project, |ledger| {
            let Some(index) = ledger.rows.iter().position(|row| row.doc_id == doc_id) else {
                return false;
            };
            let row = &mut ledger.rows[index];
            let before = row.pending_deltas.len();
            row.pending_deltas.retain(|delta| delta.key != key);
            let removed = row.pending_deltas.len() != before;
            let bare = row.pending_deltas.is_empty()
                && row.watch_globs.is_empty()
                && row.linked_req_ids.is_empty()
                && row.current_hash.is_empty()
                && row.verified_at_commit.is_none()
                && row.owed_since_commit.is_none()
                && !row.registered
                && row.drift_status == DocDriftStatus::Fresh;
            if removed && bare {
                ledger.rows.remove(index);
            }
            removed
        })
    }

    /// Register `doc_id`, or update its registration: mark it `registered`,
    /// set the owner when given and the links when `linked` is `Some`. A new
    /// row takes `hash` and `class`; an existing row keeps its hash, status,
    /// globs and deltas, so a register never undoes what the land hook
    /// recorded. Returns the row and whether anything changed.
    pub fn register(
        &self,
        project: &str,
        doc_id: &str,
        class: LivingDocClass,
        owner: &str,
        linked: Option<Vec<String>>,
        hash: &str,
    ) -> Result<(LivingDocRow, bool), String> {
        self.update(project, |ledger| {
            let index = match ledger.rows.iter().position(|row| row.doc_id == doc_id) {
                Some(index) => index,
                None => {
                    ledger.rows.push(LivingDocRow {
                        doc_id: doc_id.to_owned(),
                        class,
                        owner_scope_item_id: project.to_owned(),
                        current_hash: hash.to_owned(),
                        ..LivingDocRow::default()
                    });
                    ledger.rows.len() - 1
                }
            };
            let row = &mut ledger.rows[index];
            let before = row.clone();
            row.registered = true;
            if !owner.is_empty() {
                row.owner_scope_item_id = owner.to_owned();
            }
            if let Some(linked) = linked {
                row.linked_req_ids = linked;
            }
            let changed = *row != before;
            (row.clone(), changed)
        })
    }

    /// Undo a registration. A row an automatic seed rule would recreate
    /// (`keep_row`) stays, without its owner and links; any other row goes,
    /// unless it carries owed updates, which stay. Returns whether anything
    /// changed (an unregistered or unknown document changes nothing).
    pub fn unregister(
        &self,
        project: &str,
        doc_id: &str,
        keep_row: bool,
    ) -> Result<bool, String> {
        self.update(project, |ledger| {
            let Some(index) = ledger
                .rows
                .iter()
                .position(|row| row.doc_id == doc_id && row.registered)
            else {
                return false;
            };
            let row = &mut ledger.rows[index];
            row.registered = false;
            if keep_row || !row.pending_deltas.is_empty() {
                row.linked_req_ids.clear();
                if keep_row {
                    row.owner_scope_item_id = project.to_owned();
                }
            } else {
                ledger.rows.remove(index);
                ledger.findings.remove(doc_id);
            }
            true
        })
    }

    /// The keys of the deltas `doc_id` carries (empty when untracked).
    pub fn delta_keys(&self, project: &str, doc_id: &str) -> Vec<String> {
        self.ledger(project)
            .rows
            .iter()
            .find(|row| row.doc_id == doc_id)
            .map(|row| {
                row.pending_deltas
                    .iter()
                    .filter(|delta| !delta.key.is_empty())
                    .map(|delta| delta.key.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Run the structural check over every row `read_doc` can read as text
    /// (it gets the `doc_id`). Changelogs are history and are skipped. Rows
    /// with findings become `DriftDetected`; a drifted row that now checks
    /// clean returns to `OwedUpdate` if still owed, else `Fresh`. A
    /// `PendingReview` row keeps its status, with findings stored. When a
    /// known set is empty its check does not run, and what it found earlier
    /// stays. Call this after [`Self::on_landed`] with the same commit.
    ///
    /// A landed commit that a newer land has superseded is refused, so a
    /// slow check never overwrites a newer one's result.
    ///
    /// This blocks on file reads while holding the store lock: call it off
    /// async threads. `tree` and `read_doc` must not call back in.
    pub fn check_drift(
        &self,
        project: &str,
        commit_sha: &str,
        known: &KnownSymbols,
        tree: &dyn RepoTree,
        read_doc: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<DocStatusChange>, String> {
        self.update(project, |ledger| {
            if ledger.landed_commits.last().is_some_and(|last| last != commit_sha)
                && ledger.landed_commits.iter().any(|landed| landed == commit_sha)
            {
                return Err(format!("{commit_sha} is no longer the newest landed commit; check again"));
            }
            if !commit_sha.is_empty() {
                ledger.drift_checked_commit = Some(commit_sha.to_owned());
            }
            let mut changes = Vec::new();
            for row in &mut ledger.rows {
                if row.class == LivingDocClass::Changelog {
                    continue;
                }
                if repo_path(row).is_some_and(|path| !path.ends_with(".md")) {
                    continue;
                }
                // A `file:` row's id is never handed to `read_doc`.
                if row.doc_id.starts_with(FILE_PREFIX) {
                    continue;
                }
                let Some(text) = read_doc(&row.doc_id) else {
                    continue;
                };
                let mut found = check_markdown(&text, repo_path(row), known, tree);
                if let Some(earlier) = ledger.findings.remove(&row.doc_id) {
                    found.extend(earlier.into_iter().filter(|finding| match finding.kind {
                        DriftKind::UnknownTool => known.tool_names.is_empty(),
                        DriftKind::UnknownCliSubcommand => known.cli_subcommands.is_empty(),
                        _ => false,
                    }));
                }
                let from = row.drift_status;
                let clean = found.is_empty();
                if !clean {
                    ledger.findings.insert(row.doc_id.clone(), found);
                }
                // Only a review, not this check, ends a pending review.
                row.drift_status = match from {
                    DocDriftStatus::PendingReview => from,
                    _ if !clean => DocDriftStatus::DriftDetected,
                    DocDriftStatus::DriftDetected if row.owed_since_commit.is_some() => {
                        DocDriftStatus::OwedUpdate
                    }
                    DocDriftStatus::DriftDetected => DocDriftStatus::Fresh,
                    other => other,
                };
                if row.drift_status != from {
                    changes.push(DocStatusChange {
                        doc_id: row.doc_id.clone(),
                        from,
                        to: row.drift_status,
                        commit: commit_sha.to_owned(),
                    });
                }
            }
            Ok(changes)
        })?
    }

    fn write(&self, state: &LedgerFile) -> Result<(), String> {
        let fail = |error: &dyn std::fmt::Display| {
            format!("living docs ledger {}: {error}", self.path.display())
        };
        let dir = self
            .path
            .parent()
            .ok_or_else(|| fail(&"no parent directory"))?;
        std::fs::create_dir_all(dir).map_err(|error| fail(&error))?;
        let bytes = serde_json::to_vec_pretty(state).map_err(|error| fail(&error))?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|error| fail(&error))?;
        file.write_all(&bytes).map_err(|error| fail(&error))?;
        file.as_file().sync_all().map_err(|error| fail(&error))?;
        file.persist(&self.path).map_err(|error| fail(&error))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::living_docs::{FsRepoTree, default_seed_rules, seed_rows};

    #[test]
    fn the_ledger_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        store
            .update("p", |ledger| {
                seed_rows(&mut ledger.rows, default_seed_rules(), "p", |_| {
                    Some("h".into())
                });
            })
            .unwrap();
        store
            .record_exempt("p", "repo:ARCHITECTURE.md", "c1", "version bump")
            .unwrap();
        let paths = [
            "crates/ui/Cargo.toml".into(),
            "crates/engine/src/peer_git.rs".into(),
        ];
        let hash = |_: &str| Ok(Some("h".to_owned()));
        let changes = store.on_landed("p", "c1", &paths, hash, hash).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].doc_id, "repo:docs/internal/peer-link.md");
        let before = store.ledger("p");
        drop(store);
        let reopened = LivingDocStore::open(dir.path()).unwrap();
        assert_eq!(reopened.ledger("p"), before);
        assert_eq!(reopened.ledger("other"), ProjectLedger::default());
    }

    #[test]
    fn a_file_without_newer_fields_loads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(STORE_FILE),
            r#"{"projects":{"p":{"rows":[{"docId":"repo:a.md"}]}}}"#,
        )
        .unwrap();
        let ledger = LivingDocStore::open(dir.path()).unwrap().ledger("p");
        assert_eq!(ledger.rows[0].doc_id, "repo:a.md");
        assert!(ledger.exempt_receipts.is_empty() && ledger.findings.is_empty());
    }

    #[test]
    fn unknown_row_enum_values_load_without_reading_as_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let file = r#"{"projects":{"p":{"laterField":1,"rows":[
            {"docId":"repo:a.md","class":"runbook","driftStatus":"quarantined","laterField":1},
            {"docId":"repo:b.md","class":"spec","driftStatus":"owedUpdate"},
            {"docId":"repo:c.md","class":null,"driftStatus":7}]}}}"#;
        std::fs::write(dir.path().join(STORE_FILE), file).unwrap();
        let rows = LivingDocStore::open(dir.path()).unwrap().ledger("p").rows;
        assert_eq!(
            (rows[0].class, rows[0].drift_status),
            (LivingDocClass::Item, DocDriftStatus::PendingReview)
        );
        assert_eq!(
            (rows[2].class, rows[2].drift_status),
            (LivingDocClass::Item, DocDriftStatus::PendingReview)
        );
        assert_eq!(
            (rows[1].class, rows[1].drift_status),
            (LivingDocClass::Spec, DocDriftStatus::OwedUpdate)
        );
    }

    #[test]
    fn a_corrupt_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STORE_FILE), "{nope").unwrap();
        assert!(LivingDocStore::open(dir.path()).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STORE_FILE)).unwrap(),
            "{nope"
        );
    }

    fn track(store: &LivingDocStore, row: LivingDocRow) {
        store.update("p", |ledger| ledger.rows.push(row)).unwrap();
    }

    fn doc(doc_id: &str) -> LivingDocRow {
        LivingDocRow {
            doc_id: doc_id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        let store = LivingDocStore::open(&blocked).unwrap();
        std::fs::write(&blocked, "a file where the directory should be").unwrap();
        assert!(
            store
                .update("p", |ledger| ledger.rows.push(doc("repo:a.md")))
                .is_err()
        );
        assert_eq!(store.ledger("p"), ProjectLedger::default());
    }

    #[test]
    fn an_exempt_receipt_is_checked_recorded_once_and_says_when_it_is_late() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(&store, doc("repo:a.md"));
        assert!(store.record_exempt("p", "repo:a.md", "c1", "  ").is_err());
        assert!(
            store
                .record_exempt("p", "repo:typo.md", "c1", "why")
                .is_err()
        );
        assert_eq!(
            store.record_exempt("p", "repo:a.md", "c1", "first"),
            Ok(true)
        );
        assert_eq!(
            store.record_exempt("p", "repo:a.md", "c1", "second"),
            Ok(true)
        );
        let receipts = store.ledger("p").exempt_receipts;
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].reason, "second");
        let blob = |_: &str| Ok(Some("h".to_owned()));
        store.on_landed("p", "c1", &[], blob, blob).unwrap();
        assert_eq!(
            store.record_exempt("p", "repo:a.md", "c1", "late"),
            Ok(false)
        );
    }

    #[test]
    fn an_artifact_revised_before_a_watched_land_is_still_owed() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(
            &store,
            LivingDocRow {
                watch_globs: vec!["crates/**".into()],
                current_hash: "r1".into(),
                ..doc("artifact:plan")
            },
        );
        let paths = ["crates/a.rs".to_owned()];
        let none = |_: &str| Ok(None);
        let publish = |hash| {
            store
                .on_artifact_published("p", "artifact:plan", hash)
                .unwrap()
        };
        store.on_landed("p", "c1", &paths, none, none).unwrap();
        assert_eq!(publish("r1"), None);
        assert_eq!(
            store.ledger("p").rows[0].owed_since_commit.as_deref(),
            Some("c1")
        );
        assert_eq!(
            publish("r2").map(|change| change.to),
            Some(DocDriftStatus::Fresh)
        );
        assert_eq!(store.ledger("p").rows[0].owed_since_commit, None);
        store.on_landed("p", "c9", &paths, none, none).unwrap();
        let row = store.ledger("p").rows.remove(0);
        assert_eq!(row.drift_status, DocDriftStatus::OwedUpdate);
        assert_eq!(row.owed_since_commit.as_deref(), Some("c9"));
        assert_eq!(
            store.on_artifact_published("p", "artifact:other", "h"),
            Ok(None)
        );
        assert!(store.on_artifact_published("p", "repo:a.md", "h").is_err());
    }

    #[test]
    fn a_published_revision_clears_the_debt_in_every_project_tracking_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        for project in ["p", "q"] {
            store
                .update(project, |ledger| {
                    ledger.rows.push(LivingDocRow {
                        current_hash: "r1".into(),
                        drift_status: DocDriftStatus::OwedUpdate,
                        owed_since_commit: Some("c1".into()),
                        ..doc("artifact:plan")
                    });
                })
                .unwrap();
        }
        store.update("other", |ledger| ledger.rows.push(doc("artifact:other"))).unwrap();
        assert!(store.on_artifact_revision("plan", "r1").unwrap().is_empty());
        assert_eq!(store.on_artifact_revision("plan", "r2").unwrap().len(), 2);
        for project in ["p", "q"] {
            let row = store.ledger(project).rows.remove(0);
            assert_eq!(row.drift_status, DocDriftStatus::Fresh);
            assert_eq!(row.owed_since_commit, None);
        }
        assert_eq!(store.ledger("other").rows[0].drift_status, DocDriftStatus::default());
        assert!(store.on_artifact_revision("untracked", "h").unwrap().is_empty());
    }

    #[test]
    fn the_drift_check_keeps_a_pending_review() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(
            &store,
            LivingDocRow {
                drift_status: DocDriftStatus::PendingReview,
                ..doc("repo:a.md")
            },
        );
        let tree = FsRepoTree::new(dir.path());
        for (text, found) in [("[gone](gone.md)", 1), ("fine", 0)] {
            let changes = store
                .check_drift("p", "c1", &KnownSymbols::default(), &tree, |_| {
                    Some(text.into())
                })
                .unwrap();
            assert!(changes.is_empty());
            let ledger = store.ledger("p");
            assert_eq!(ledger.rows[0].drift_status, DocDriftStatus::PendingReview);
            assert_eq!(ledger.findings.len(), found);
        }
    }

    #[test]
    fn a_check_that_did_not_run_keeps_what_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(&store, doc("repo:a.md"));
        let tree = FsRepoTree::new(dir.path());
        let known = KnownSymbols {
            tool_names: ["read_chat".to_owned()].into(),
            cli_subcommands: ["mcp".to_owned()].into(),
        };
        let text = |_: &str| Some("`work_queue_gone` `mast gone`".to_owned());
        store.check_drift("p", "c1", &known, &tree, text).unwrap();
        let before = store.ledger("p");
        assert_eq!(before.findings["repo:a.md"].len(), 2);
        store
            .check_drift("p", "c2", &KnownSymbols::default(), &tree, text)
            .unwrap();
        // Only the checked commit moves on.
        let after = store.ledger("p");
        assert_eq!(after.drift_checked_commit.as_deref(), Some("c2"));
        assert_eq!(ProjectLedger { drift_checked_commit: before.drift_checked_commit.clone(), ..after }, before);
    }

    #[test]
    fn a_check_of_a_superseded_land_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(&store, doc("repo:a.md"));
        store.update("p", |ledger| ledger.landed_commits.extend(["c1".to_owned(), "c2".to_owned()])).unwrap();
        let tree = FsRepoTree::new(dir.path());
        let text = |_: &str| Some("[gone](gone.md)".to_owned());
        let before = store.ledger("p");
        let err = store.check_drift("p", "c1", &KnownSymbols::default(), &tree, text).unwrap_err();
        assert!(err.contains("no longer the newest"), "{err}");
        assert_eq!(store.ledger("p"), before);
        assert_eq!(store.check_drift("p", "c2", &KnownSymbols::default(), &tree, text).unwrap().len(), 1);
        assert_eq!(store.ledger("p").drift_checked_commit.as_deref(), Some("c2"));
    }

    #[test]
    fn an_owed_update_is_idempotent_on_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        assert!(store.owe_update("p", "", "p", "k", "s").is_err(), "a document is needed");
        assert!(store.owe_update("p", "repo:a.md", "p", "", "s").is_err(), "a key is needed");
        assert_eq!(store.owe_update("p", "repo:a.md", "proj", "directive:d1", "D-1 is replaced"), Ok(true));
        // A retry, another trigger or a new operation id: no second delta, no change.
        assert_eq!(store.owe_update("p", "repo:a.md", "proj", "directive:d1", "D-1 is replaced"), Ok(false));
        let before = store.ledger("p");
        assert_eq!(before.rows.len(), 1);
        assert_eq!(before.rows[0].pending_deltas.len(), 1);
        assert_eq!(before.rows[0].pending_deltas[0].key, "directive:d1");
        assert_eq!(before.rows[0].owner_scope_item_id, "proj", "an untracked document gets a bare row");
        // A changed summary updates the delta in place; another directive adds one.
        assert_eq!(store.owe_update("p", "repo:a.md", "proj", "directive:d1", "D-1 is replaced by D-4"), Ok(true));
        assert_eq!(store.owe_update("p", "repo:a.md", "proj", "directive:d2", "D-2 expired"), Ok(true));
        let rows = store.ledger("p").rows;
        assert_eq!(rows[0].pending_deltas.len(), 2);
        assert_eq!(rows[0].pending_deltas[0].summary, "D-1 is replaced by D-4");
        assert_eq!(store.delta_keys("p", "repo:a.md"), ["directive:d1", "directive:d2"]);
        // The write survives a reopen.
        drop(store);
        let reopened = LivingDocStore::open(dir.path()).unwrap();
        assert_eq!(reopened.delta_keys("p", "repo:a.md").len(), 2);
    }

    #[test]
    fn a_tracked_document_keeps_its_status_and_class_when_it_is_owed_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(
            &store,
            LivingDocRow {
                class: LivingDocClass::Arch,
                drift_status: DocDriftStatus::OwedUpdate,
                owed_since_commit: Some("c0".into()),
                ..doc("repo:a.md")
            },
        );
        store.owe_update("p", "repo:a.md", "proj", "directive:d1", "s").unwrap();
        let row = &store.ledger("p").rows[0];
        assert_eq!((row.class, row.drift_status), (LivingDocClass::Arch, DocDriftStatus::OwedUpdate));
        assert_eq!(row.owed_since_commit.as_deref(), Some("c0"));
    }

    #[test]
    fn clearing_the_last_delta_removes_a_bare_row_and_keeps_a_tracked_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        store.owe_update("p", "repo:bare.md", "proj", "directive:d1", "s").unwrap();
        store.owe_update("p", "repo:bare.md", "proj", "directive:d2", "s").unwrap();
        assert_eq!(store.clear_delta("p", "repo:bare.md", "directive:d1"), Ok(true));
        assert_eq!(store.clear_delta("p", "repo:bare.md", "directive:d1"), Ok(false), "a repeat removes nothing");
        assert_eq!(store.ledger("p").rows.len(), 1, "one delta left, so the row stays");
        assert_eq!(store.clear_delta("p", "repo:bare.md", "directive:d2"), Ok(true));
        assert!(store.ledger("p").rows.is_empty(), "a row that only carried deltas goes with its last one");
        assert_eq!(store.clear_delta("p", "repo:nothing.md", "directive:d1"), Ok(false));

        track(
            &store,
            LivingDocRow { watch_globs: vec!["crates/**".into()], current_hash: "h".into(), ..doc("artifact:plan") },
        );
        store.owe_update("p", "artifact:plan", "proj", "directive:d1", "s").unwrap();
        assert_eq!(store.clear_delta("p", "artifact:plan", "directive:d1"), Ok(true));
        assert_eq!(store.ledger("p").rows.len(), 1, "a tracked row is never removed");
        assert!(store.delta_keys("p", "artifact:plan").is_empty());
    }

    #[test]
    fn a_worker_note_without_a_key_is_not_a_directive_delta() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        track(
            &store,
            LivingDocRow {
                pending_deltas: vec![DocDeltaRef { work_item_id: "w".into(), summary: "note".into(), ..Default::default() }],
                ..doc("repo:a.md")
            },
        );
        store.owe_update("p", "repo:a.md", "proj", "directive:d1", "s").unwrap();
        assert_eq!(store.delta_keys("p", "repo:a.md"), ["directive:d1"], "a note has no key to list");
        store.clear_delta("p", "repo:a.md", "directive:d1").unwrap();
        assert_eq!(store.ledger("p").rows[0].pending_deltas.len(), 1, "the worker note stays");
    }

    #[test]
    fn the_drift_check_never_hands_a_file_row_to_the_reader() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        let file_id = crate::living_docs::file_doc_id("dev-1", "C:\\notes\\a.md");
        store.owe_update("p", &file_id, "proj", "directive:d1", "s").unwrap();
        track(&store, doc("repo:a.md"));
        let tree = FsRepoTree::new(dir.path());
        let seen = std::sync::Mutex::new(Vec::new());
        store
            .check_drift("p", "c1", &KnownSymbols::default(), &tree, |id| {
                seen.lock().unwrap().push(id.to_owned());
                Some("fine".into())
            })
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["repo:a.md"]);
    }

    #[test]
    fn the_drift_check_flags_rows_and_restores_them_when_fixed() {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        store
            .update("p", |ledger| {
                for (doc_id, class) in [
                    ("repo:a.md", LivingDocClass::Arch),
                    ("repo:log.md", LivingDocClass::Changelog),
                ] {
                    ledger.rows.push(LivingDocRow {
                        doc_id: doc_id.into(),
                        class,
                        owed_since_commit: Some("c0".into()),
                        drift_status: DocDriftStatus::OwedUpdate,
                        ..Default::default()
                    });
                }
            })
            .unwrap();
        let tree = FsRepoTree::new(dir.path());
        let known = KnownSymbols::default();
        let changes = store
            .check_drift("p", "c1", &known, &tree, |_| Some("[gone](gone.md)".into()))
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].to, DocDriftStatus::DriftDetected);
        assert_eq!(store.ledger("p").findings["repo:a.md"][0].symbol, "gone.md");
        store
            .check_drift("p", "c2", &known, &tree, |_| Some("fine".into()))
            .unwrap();
        let ledger = store.ledger("p");
        assert_eq!(ledger.rows[0].drift_status, DocDriftStatus::OwedUpdate);
        assert!(ledger.findings.is_empty());
    }
}
