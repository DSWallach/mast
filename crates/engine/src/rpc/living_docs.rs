//! The living-docs ledger actions the UI calls (capability
//! `living-docs-ledger-v1`): exempt a commit and check drift now. Reading,
//! registering and dismissing live in `GetLivingDocs`, `RegisterLivingDoc`
//! and `DismissOwedUpdate`. Both run git and file reads, so each is a plain
//! fn returning a boxed future that does its work on a blocking thread (the
//! STACK RULE on `EngineRpc::handle`).

use super::*;
use mast_proto::project_document_inventory::{
    CheckLivingDocDriftParams, CheckLivingDocDriftReply, ExemptLivingDocCommitParams,
    ExemptLivingDocCommitReply, LivingDocStatusChange,
};

type Boxed<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<RpcReply, RpcError>> + Send + 'a>>;

/// `git -C dir rev-parse --verify <rev>^{commit}`: the full commit id, if the
/// repository has it.
/// `rev` is `HEAD` or a hex id ([`hex_id`]), never an option.
fn resolve_commit(dir: &std::path::Path, rev: &str) -> Option<String> {
    let out = crate::living_docs::land::git(dir, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty())
}

/// A commit id or a prefix of one: 7 to 64 hex digits (7, as releasing a
/// failed land matches a prefix of at least 7).
fn hex_id(commit: &str) -> bool {
    (7..=64).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

fn full_hex_id(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

impl EngineRpc {
    /// The live project `project_id` of a Space this device hosts, and the
    /// ledger; the error says which is missing.
    fn hosted_ledger(
        &self,
        space_id: &str,
        project_id: &str,
    ) -> Result<(mast_proto::Space, std::sync::Arc<crate::living_docs::LivingDocStore>), RpcError> {
        let space = crate::living_docs::env::require_hosting(&self.workspace, space_id).map_err(RpcError::Failed)?;
        let store = self
            .sessions
            .agent_tokens()
            .pending_handoffs
            .living_docs()
            .ok_or_else(|| RpcError::Failed("the living-docs ledger is unavailable on this engine".into()))?;
        let snapshot = self.work_outline.snapshot(space_id);
        if !snapshot.item(project_id).is_some_and(|item| item.is_project && item.archived_at.is_none()) {
            return Err(RpcError::BadParams("projectId is not a live project".into()));
        }
        Ok((space, store))
    }

    /// `ExemptLivingDocCommit`: the user records that one commit needs no
    /// update to the document. A short id is resolved in the Space's
    /// repository; a commit it does not have must be given in full. A failed
    /// doc-debt apply of that commit is released, as the agent tool does.
    pub(super) fn exempt_living_doc_commit(&self, params: serde_json::Value) -> Boxed<'_> {
        Box::pin(async move {
            let p: ExemptLivingDocCommitParams = parse_params(params)?;
            let (space, store) = self.hosted_ledger(&p.space_id, &p.project_id)?;
            let doc_id = crate::living_docs::register::normalize_doc_id(&p.doc_id).map_err(RpcError::BadParams)?;
            let (commit, reason) = (p.commit.trim().to_owned(), p.reason.trim().to_owned());
            if commit.is_empty() || reason.is_empty() {
                return Err(RpcError::BadParams("an exemption needs a commit and a reason".into()));
            }
            if !hex_id(&commit) {
                return Err(RpcError::BadParams(format!("{commit:?} is not a commit id")));
            }
            let project = p.project_id.clone();
            let reply = tokio::task::spawn_blocking(move || -> Result<ExemptLivingDocCommitReply, RpcError> {
                let commit = match resolve_commit(std::path::Path::new(&space.path), &commit) {
                    Some(full) => full,
                    None if full_hex_id(&commit) => commit.to_ascii_lowercase(),
                    None => {
                        return Err(RpcError::BadParams(format!(
                            "{commit} is not a unique commit of this project's repository; give the full commit id"
                        )));
                    }
                };
                let applies = store.record_exempt(&project, &doc_id, &commit, &reason).map_err(RpcError::Failed)?;
                let released_land = store.release_failed_apply(&project, &commit);
                Ok(ExemptLivingDocCommitReply { doc_id, commit, applies, released_land })
            })
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))??;
            RpcReply::value(&reply)
        })
    }

    /// `CheckLivingDocDrift`: run the structural drift check now against the
    /// project's newest landed commit, as a land does; the commit checked out
    /// in the Space folder is used only before anything has landed. A land
    /// that arrives during the check wins: the store refuses the older commit.
    pub(super) fn check_living_doc_drift(&self, params: serde_json::Value) -> Boxed<'_> {
        Box::pin(async move {
            let p: CheckLivingDocDriftParams = parse_params(params)?;
            let (space, store) = self.hosted_ledger(&p.space_id, &p.project_id)?;
            let reply = tokio::task::spawn_blocking(move || -> Result<CheckLivingDocDriftReply, RpcError> {
                let repo = std::path::Path::new(&space.path);
                let landed = store.ledger(&p.project_id).landed_commits.last().cloned();
                let commit = match landed {
                    Some(landed) => landed,
                    None => resolve_commit(repo, "HEAD")
                        .ok_or_else(|| RpcError::Failed("the Space folder has no commit checked out".into()))?,
                };
                let known = crate::living_docs::land::known_symbols();
                let changes = crate::living_docs::land::check_drift_at_commit(&store, &p.project_id, repo, &commit, &known)
                    .map_err(RpcError::Failed)?;
                Ok(CheckLivingDocDriftReply {
                    commit,
                    changes: changes
                        .into_iter()
                        .map(|change| LivingDocStatusChange { doc_id: change.doc_id, from: change.from, to: change.to })
                        .collect(),
                })
            })
            .await
            .map_err(|e| RpcError::Failed(e.to_string()))??;
            RpcReply::value(&reply)
        })
    }
}
