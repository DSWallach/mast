//! `RegisterLivingDoc`: an orchestrator registers a document as a Living Doc
//! of its project, links it to the pinned plan's requirements, or undoes
//! that. One core for the RPC and the `living_doc_register` tool; the caller
//! supplies the facts only its engine knows through [`RegisterEnv`].
//!
//! Registering sets `registered`, the owner, `linked_req_ids` and adds any
//! `watch_globs`. The land hook and the seed rules never touch the first three,
//! and a register never touches the hash, status, existing watch globs or owed
//! updates.

use mast_proto::project_document_inventory::{RegisterLivingDocParams, RegisterLivingDocReply};

use super::{
    ARTIFACT_PREFIX, LivingDocClass, REPO_PREFIX, default_seed_rules, store::LivingDocStore,
};

/// Most requirement ids one row may link.
pub const MAX_LINKED_REQS: usize = 64;
/// Most watch globs one register may add.
pub const MAX_WATCH_GLOBS: usize = 64;

/// What the hosting engine knows. Every method may block briefly.
pub trait RegisterEnv {
    /// The document's current hash; `None` when it does not exist (a repo
    /// path missing from the project's checkout, an unknown or archived
    /// artifact, an artifact of another Space).
    fn doc_hash(&self, project: &str, doc_id: &str) -> Result<Option<String>, String>;
    /// The `REQ` ids of the project's pinned plan. `Err` says why there are
    /// none to check against (no pinned plan, unreadable, on another device).
    fn plan_req_ids(&self, project: &str) -> Result<Vec<String>, String>;
    /// Whether `item` is the project or lies inside it.
    fn item_in_project(&self, project: &str, item: &str) -> bool;
    /// `Ok(true)`: this operation already applied with these inputs.
    /// `Err`: the operation id was used with other inputs.
    fn replayed(&self, project: &str, operation_id: &str, inputs: &str) -> Result<bool, String>;
    /// Record that the operation applied.
    fn mark_applied(&self, project: &str, operation_id: &str, inputs: &str) -> Result<(), String>;
}

/// `repo:<path>` or `artifact:<id>`; a bare path means `repo:`. A repo path
/// must be relative and stay inside the checkout.
pub fn normalize_doc_id(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("docId is required".to_owned());
    }
    if let Some(id) = raw.strip_prefix(ARTIFACT_PREFIX) {
        let id = id.trim();
        return if id.is_empty() {
            Err("docId artifact: needs an artifact id".to_owned())
        } else {
            Ok(format!("{ARTIFACT_PREFIX}{id}"))
        };
    }
    if raw.starts_with("file:") {
        return Err("only repo: and artifact: documents can be registered".to_owned());
    }
    let path = raw.strip_prefix(REPO_PREFIX).unwrap_or(raw).trim();
    let clean = !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    if !clean {
        return Err(format!("{path:?} is not a path inside the repository"));
    }
    Ok(format!("{REPO_PREFIX}{path}"))
}

/// A watch glob is repo-relative: not empty, not absolute, no backslash or NUL,
/// and no empty, `.` or `..` segment (such a glob could never match a path).
fn normalize_watch_glob(raw: &str) -> Result<String, String> {
    let glob = raw.trim();
    let clean = !glob.is_empty()
        && !glob.contains('\\')
        && !glob.contains('\0')
        && glob.split('/').all(|part| !part.is_empty() && part != "." && part != "..");
    if clean {
        Ok(glob.to_owned())
    } else {
        Err(format!("watchGlobs holds {glob:?}, which is not a repo-relative glob"))
    }
}

/// The watch globs a built-in seed rule gives `doc_id`; seeding adds them back.
fn seed_rule_globs(doc_id: &str) -> &'static [&'static str] {
    let Some(path) = doc_id.strip_prefix(REPO_PREFIX) else {
        return &[];
    };
    default_seed_rules()
        .iter()
        .find(|rule| rule.doc_path == path)
        .map(|rule| rule.watch_globs)
        .unwrap_or(&[])
}

fn seed_rule_class(doc_id: &str) -> Option<LivingDocClass> {
    let path = doc_id.strip_prefix(REPO_PREFIX)?;
    default_seed_rules()
        .iter()
        .find(|rule| rule.doc_path == path)
        .map(|rule| rule.class)
}

/// Run one register or unregister. Idempotent: the same operation id with the
/// same inputs answers the row as it is now, with `replayed`; the same id with
/// other inputs is refused. A repeat with a new id and the same fields writes
/// nothing (`changed: false`).
pub fn apply(
    store: &LivingDocStore,
    env: &dyn RegisterEnv,
    params: &RegisterLivingDocParams,
) -> Result<RegisterLivingDocReply, String> {
    let project = params.project_id.trim();
    let operation_id = params.operation_id.trim();
    if project.is_empty() || operation_id.is_empty() {
        return Err("projectId and operationId are required".to_owned());
    }
    let register = match params.op.trim() {
        "" | "register" => true,
        "unregister" => false,
        other => return Err(format!("op must be register or unregister, not {other:?}")),
    };
    let doc_id = normalize_doc_id(&params.doc_id)?;
    let owner = params.owner_scope_item_id.trim();
    let linked = params.linked_req_ids.as_ref().map(|ids| {
        let mut ids: Vec<String> = ids.iter().map(|id| id.trim().to_owned()).collect();
        ids.sort();
        ids.dedup();
        ids
    });
    if !register
        && (!owner.is_empty() || linked.is_some() || !params.watch_globs.is_empty() || !params.remove_watch_globs.is_empty())
    {
        return Err("unregister takes only the document".to_owned());
    }
    if params.watch_globs.len() > MAX_WATCH_GLOBS {
        return Err(format!("watchGlobs takes at most {MAX_WATCH_GLOBS} globs"));
    }
    let mut globs = params
        .watch_globs
        .iter()
        .map(|glob| normalize_watch_glob(glob))
        .collect::<Result<Vec<_>, _>>()?;
    globs.sort();
    globs.dedup();
    if params.remove_watch_globs.len() > MAX_WATCH_GLOBS {
        return Err(format!("removeWatchGlobs takes at most {MAX_WATCH_GLOBS} globs"));
    }
    let mut removed = params
        .remove_watch_globs
        .iter()
        .map(|glob| normalize_watch_glob(glob))
        .collect::<Result<Vec<_>, _>>()?;
    removed.sort();
    removed.dedup();
    if let Some(both) = removed.iter().find(|glob| globs.contains(glob)) {
        return Err(format!("{both:?} is both added and removed"));
    }
    if let Some(seeded) = removed.iter().find(|glob| seed_rule_globs(&doc_id).contains(&glob.as_str())) {
        return Err(format!("{seeded:?} comes from a built-in rule for this document and cannot be removed"));
    }
    // Older callers never send removals, so their inputs keep the same shape.
    let inputs = if removed.is_empty() {
        format!("{register}|{doc_id}|{owner}|{linked:?}|{globs:?}")
    } else {
        format!("{register}|{doc_id}|{owner}|{linked:?}|{globs:?}|-{removed:?}")
    };
    let current_row = || {
        store
            .ledger(project)
            .rows
            .into_iter()
            .find(|row| row.doc_id == doc_id)
    };
    if env.replayed(project, operation_id, &inputs)? {
        return Ok(RegisterLivingDocReply { row: current_row(), changed: false, replayed: true });
    }
    let reply = if register {
        if !owner.is_empty() && !env.item_in_project(project, owner) {
            return Err(format!("owner {owner} is not inside project {project}"));
        }
        if let Some(ids) = &linked {
            if ids.iter().any(String::is_empty) {
                return Err("linkedReqIds holds an empty id".to_owned());
            }
            if ids.len() > MAX_LINKED_REQS {
                return Err(format!("linkedReqIds takes at most {MAX_LINKED_REQS} ids"));
            }
            if !ids.is_empty() {
                let known = env.plan_req_ids(project)?;
                let unknown: Vec<&str> = ids
                    .iter()
                    .filter(|id| !known.contains(id))
                    .map(String::as_str)
                    .collect();
                if !unknown.is_empty() {
                    return Err(format!(
                        "not requirements of the pinned plan: {} (it has {})",
                        unknown.join(", "),
                        known.join(", ")
                    ));
                }
            }
        }
        let hash = env
            .doc_hash(project, &doc_id)?
            .ok_or_else(|| format!("{doc_id} does not exist in this project"))?;
        let class = seed_rule_class(&doc_id).unwrap_or_default();
        let (mut row, mut changed) = store.register(project, &doc_id, class, owner, linked, &hash)?;
        if !globs.is_empty() || !removed.is_empty() {
            let (merged, added) = store
                .update(project, |ledger| {
                    let row = ledger.rows.iter_mut().find(|row| row.doc_id == doc_id)?;
                    let before = row.watch_globs.clone();
                    row.watch_globs.retain(|glob| !removed.contains(glob));
                    for glob in &globs {
                        if !row.watch_globs.contains(glob) {
                            row.watch_globs.push(glob.clone());
                        }
                    }
                    Some((row.clone(), row.watch_globs != before))
                })?
                .ok_or_else(|| format!("{doc_id} was unregistered while its watchGlobs were being added; retry"))?;
            row = merged;
            changed |= added;
        }
        RegisterLivingDocReply { row: Some(row), changed, replayed: false }
    } else {
        let keep = seed_rule_class(&doc_id).is_some();
        let changed = store.unregister(project, &doc_id, keep)?;
        RegisterLivingDocReply { row: current_row(), changed, replayed: false }
    };
    // `replayed()` ran before the write and `mark_applied` runs after it. A crash
    // between the two, or a `mark_applied` error, fails the call although the
    // write happened. The retry then reports `changed: false`, so it is safe,
    // but the first caller sees a failure.
    env.mark_applied(project, operation_id, &inputs)?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::living_docs::{DocDriftStatus, seed_rows};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    struct Fake {
        docs: RefCell<BTreeMap<String, String>>,
        reqs: RefCell<Result<Vec<String>, String>>,
        applied: RefCell<Vec<(String, String)>>,
    }

    impl Fake {
        fn with_docs(docs: &[&str]) -> Self {
            let fake = Fake {
                docs: RefCell::default(),
                reqs: RefCell::new(Ok(Vec::new())),
                applied: RefCell::default(),
            };
            for doc in docs {
                fake.docs.borrow_mut().insert((*doc).to_owned(), format!("hash-{doc}"));
            }
            *fake.reqs.borrow_mut() = Ok(vec!["REQ-1".into(), "REQ-2".into()]);
            fake
        }
    }

    impl RegisterEnv for Fake {
        fn doc_hash(&self, _: &str, doc_id: &str) -> Result<Option<String>, String> {
            Ok(self.docs.borrow().get(doc_id).cloned())
        }
        fn plan_req_ids(&self, _: &str) -> Result<Vec<String>, String> {
            self.reqs.borrow().clone()
        }
        fn item_in_project(&self, _: &str, item: &str) -> bool {
            item.starts_with("in-")
        }
        fn replayed(&self, _: &str, op: &str, inputs: &str) -> Result<bool, String> {
            match self.applied.borrow().iter().find(|(o, _)| o == op) {
                None => Ok(false),
                Some((_, i)) if i == inputs => Ok(true),
                Some(_) => Err("operationId was already used with different inputs".into()),
            }
        }
        fn mark_applied(&self, _: &str, op: &str, inputs: &str) -> Result<(), String> {
            self.applied.borrow_mut().push((op.into(), inputs.into()));
            Ok(())
        }
    }

    fn params(op: &str, doc: &str, key: &str, reqs: Option<&[&str]>) -> RegisterLivingDocParams {
        RegisterLivingDocParams {
            space_id: "s".into(),
            project_id: "p".into(),
            op: op.into(),
            doc_id: doc.into(),
            operation_id: key.into(),
            linked_req_ids: reqs.map(|r| r.iter().map(|s| (*s).to_owned()).collect()),
            ..Default::default()
        }
    }

    fn store() -> (tempfile::TempDir, LivingDocStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn registers_links_and_survives_reopen() {
        let (dir, store) = store();
        let env = Fake::with_docs(&["repo:docs/a.md"]);
        let reply = apply(&store, &env, &params("", "docs/a.md", "k1", Some(&["REQ-2", "REQ-1", "REQ-2"]))).unwrap();
        let row = reply.row.unwrap();
        assert!(reply.changed && !reply.replayed && row.registered);
        assert_eq!(row.doc_id, "repo:docs/a.md");
        assert_eq!(row.linked_req_ids, ["REQ-1", "REQ-2"]);
        assert_eq!(row.current_hash, "hash-repo:docs/a.md");
        let again = LivingDocStore::open(dir.path()).unwrap();
        assert_eq!(again.ledger("p").rows, vec![row]);
    }

    #[test]
    fn a_replay_changes_nothing_and_other_inputs_conflict() {
        let (_dir, store) = store();
        let env = Fake::with_docs(&["repo:docs/a.md"]);
        apply(&store, &env, &params("register", "docs/a.md", "k1", Some(&["REQ-1"]))).unwrap();
        let replay = apply(&store, &env, &params("register", "docs/a.md", "k1", Some(&["REQ-1"]))).unwrap();
        assert!(replay.replayed && !replay.changed);
        assert!(apply(&store, &env, &params("register", "docs/a.md", "k1", Some(&["REQ-2"]))).is_err());
        // A new key with the same fields writes nothing.
        let same = apply(&store, &env, &params("register", "docs/a.md", "k2", Some(&["REQ-1"]))).unwrap();
        assert!(!same.changed && !same.replayed);
    }

    #[test]
    fn requirement_ids_must_belong_to_the_pinned_plan() {
        let (_dir, store) = store();
        let env = Fake::with_docs(&["repo:docs/a.md"]);
        let err = apply(&store, &env, &params("register", "docs/a.md", "k1", Some(&["REQ-9"]))).unwrap_err();
        assert!(err.contains("REQ-9"), "{err}");
        assert!(store.ledger("p").rows.is_empty());
        *env.reqs.borrow_mut() = Err("the project has no pinned plan".into());
        assert!(apply(&store, &env, &params("register", "docs/a.md", "k2", Some(&["REQ-1"]))).is_err());
        // No links, or clearing them, needs no plan.
        assert!(apply(&store, &env, &params("register", "docs/a.md", "k3", Some(&[]))).is_ok());
        assert!(apply(&store, &env, &params("register", "docs/a.md", "k4", None)).is_ok());
    }

    #[test]
    fn a_missing_document_or_a_foreign_owner_is_refused() {
        let (_dir, store) = store();
        let env = Fake::with_docs(&[]);
        assert!(apply(&store, &env, &params("register", "docs/gone.md", "k1", None)).is_err());
        assert!(apply(&store, &env, &params("register", "../x.md", "k2", None)).is_err());
        assert!(apply(&store, &env, &params("register", "file:dev:/etc/x", "k3", None)).is_err());
        env.docs.borrow_mut().insert("artifact:a1".into(), "h".into());
        let mut with_owner = params("register", "artifact:a1", "k4", None);
        with_owner.owner_scope_item_id = "elsewhere".into();
        assert!(apply(&store, &env, &with_owner).is_err());
        with_owner.owner_scope_item_id = "in-lead".into();
        with_owner.operation_id = "k5".into();
        assert_eq!(apply(&store, &env, &with_owner).unwrap().row.unwrap().owner_scope_item_id, "in-lead");
    }

    #[test]
    fn seeding_and_the_land_hook_leave_registered_fields_alone() {
        let (_dir, store) = store();
        let rule = default_seed_rules().first().expect("a seed rule").doc_path;
        let doc = format!("{REPO_PREFIX}{rule}");
        let env = Fake::with_docs(&[doc.as_str()]);
        let mut p = params("register", rule, "k1", Some(&["REQ-1"]));
        p.owner_scope_item_id = "in-owner".into();
        apply(&store, &env, &p).unwrap();
        store
            .update("p", |ledger| {
                seed_rows(&mut ledger.rows, default_seed_rules(), "p", |_| Some("other".into()));
            })
            .unwrap();
        let row = store.ledger("p").rows.into_iter().find(|r| r.doc_id == doc).unwrap();
        assert!(row.registered);
        assert_eq!(row.owner_scope_item_id, "in-owner");
        assert_eq!(row.linked_req_ids, ["REQ-1"]);
        assert!(!row.watch_globs.is_empty(), "seeding still adds its globs");
        // A later register keeps what the land hook recorded.
        store
            .update("p", |ledger| {
                let row = ledger.rows.iter_mut().find(|r| r.doc_id == doc).unwrap();
                row.drift_status = DocDriftStatus::OwedUpdate;
                row.owed_since_commit = Some("c1".into());
            })
            .unwrap();
        apply(&store, &env, &params("register", rule, "k2", Some(&["REQ-2"]))).unwrap();
        let row = store.ledger("p").rows.into_iter().find(|r| r.doc_id == doc).unwrap();
        assert_eq!(row.drift_status, DocDriftStatus::OwedUpdate);
        assert_eq!(row.owed_since_commit.as_deref(), Some("c1"));
        assert_eq!(row.current_hash, format!("hash-{doc}"), "register keeps the recorded hash");
    }

    #[test]
    fn watch_globs_merge_dedupe_and_owe_the_doc_on_a_matching_land() {
        let (_dir, store) = store();
        let env = Fake::with_docs(&["artifact:plan"]);
        let mut p = params("register", "artifact:plan", "k1", None);
        p.watch_globs = vec!["crates/engine/**".into(), " crates/engine/**".into(), "docs/*.md".into()];
        let reply = apply(&store, &env, &p).unwrap();
        assert!(reply.changed);
        assert_eq!(reply.row.unwrap().watch_globs, ["crates/engine/**", "docs/*.md"]);
        let mut again = params("register", "artifact:plan", "k2", None);
        again.watch_globs = vec!["crates/engine/**".into(), "crates/proto/**".into()];
        assert!(apply(&store, &env, &again).unwrap().changed);
        let mut same = again.clone();
        same.operation_id = "k3".into();
        assert!(!apply(&store, &env, &same).unwrap().changed);
        let none = |_: &str| Ok(None);
        store
            .on_landed("p", "c1", &["crates/engine/src/lib.rs".to_owned()], none, none)
            .unwrap();
        let row = store.ledger("p").rows.remove(0);
        assert_eq!(row.watch_globs, ["crates/engine/**", "docs/*.md", "crates/proto/**"]);
        assert_eq!(row.drift_status, DocDriftStatus::OwedUpdate);
        assert_eq!(row.owed_since_commit.as_deref(), Some("c1"));
    }

    #[test]
    fn omitting_watch_globs_keeps_them_and_bad_globs_are_refused() {
        let (_dir, store) = store();
        let env = Fake::with_docs(&["repo:docs/a.md"]);
        let mut p = params("register", "docs/a.md", "k1", None);
        p.watch_globs = vec!["src/**".into()];
        apply(&store, &env, &p).unwrap();
        let plain = apply(&store, &env, &params("register", "docs/a.md", "k2", Some(&["REQ-1"]))).unwrap();
        assert_eq!(plain.row.unwrap().watch_globs, ["src/**"]);
        for (n, bad) in ["/etc/**", "../x/**", "a/../b", "", "  ", "a\\b", "./src/**", "a//b", "src/**/"].into_iter().enumerate() {
            let mut p = params("register", "docs/a.md", &format!("bad{n}"), None);
            p.watch_globs = vec![bad.into()];
            assert!(apply(&store, &env, &p).is_err(), "{bad:?}");
        }
        let mut many = params("register", "docs/a.md", "many", None);
        many.watch_globs = (0..=MAX_WATCH_GLOBS).map(|n| format!("d{n}/**")).collect();
        assert!(apply(&store, &env, &many).is_err());
        let mut unreg = params("unregister", "docs/a.md", "u", None);
        unreg.watch_globs = vec!["x/**".into()];
        assert!(apply(&store, &env, &unreg).is_err());
        assert_eq!(store.ledger("p").rows[0].watch_globs, ["src/**"]);
    }

    #[test]
    fn unregister_keeps_a_seeded_row_and_removes_the_rest() {
        let (_dir, store) = store();
        let seeded = default_seed_rules().first().unwrap().doc_path;
        let seeded_id = format!("{REPO_PREFIX}{seeded}");
        let env = Fake::with_docs(&[seeded_id.as_str(), "repo:docs/a.md"]);
        apply(&store, &env, &params("register", seeded, "k1", Some(&["REQ-1"]))).unwrap();
        apply(&store, &env, &params("register", "docs/a.md", "k2", None)).unwrap();
        assert!(apply(&store, &env, &params("unregister", seeded, "k3", None)).unwrap().changed);
        assert!(apply(&store, &env, &params("unregister", "docs/a.md", "k4", None)).unwrap().changed);
        let rows = store.ledger("p").rows;
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].registered && rows[0].linked_req_ids.is_empty());
        // Unknown or already unregistered: nothing changes.
        assert!(!apply(&store, &env, &params("unregister", "docs/a.md", "k5", None)).unwrap().changed);
    }

    #[test]
    fn register_removes_watch_globs_but_not_a_seed_rules_own() {
        let (_dir, store) = store();
        let seeded = default_seed_rules().first().unwrap();
        let seeded_id = format!("{REPO_PREFIX}{}", seeded.doc_path);
        let env = Fake::with_docs(&["repo:docs/a.md", seeded_id.as_str()]);
        let mut add = params("register", "docs/a.md", "g1", None);
        add.watch_globs = vec!["src/**".into(), "lib/**".into()];
        apply(&store, &env, &add).unwrap();
        let mut swap = params("register", "docs/a.md", "g2", None);
        swap.remove_watch_globs = vec!["src/**".into()];
        swap.watch_globs = vec!["app/**".into()];
        let reply = apply(&store, &env, &swap).unwrap();
        assert!(reply.changed);
        assert_eq!(reply.row.unwrap().watch_globs, ["lib/**", "app/**"]);
        // A replay with the same key answers without writing again.
        assert!(apply(&store, &env, &swap).unwrap().replayed);
        // Removing a glob the row lacks changes nothing.
        let mut absent = params("register", "docs/a.md", "g3", None);
        absent.remove_watch_globs = vec!["src/**".into()];
        assert!(!apply(&store, &env, &absent).unwrap().changed);
        let mut both = params("register", "docs/a.md", "g4", None);
        both.watch_globs = vec!["x/**".into()];
        both.remove_watch_globs = vec!["x/**".into()];
        assert!(apply(&store, &env, &both).is_err());
        let mut builtin = params("register", seeded.doc_path, "g5", None);
        builtin.remove_watch_globs = vec![seeded.watch_globs[0].to_owned()];
        let err = apply(&store, &env, &builtin).unwrap_err();
        assert!(err.contains("built-in rule"), "{err}");
        let mut unreg = params("unregister", "docs/a.md", "g6", None);
        unreg.remove_watch_globs = vec!["lib/**".into()];
        assert!(apply(&store, &env, &unreg).is_err());
    }

    #[test]
    fn unregister_keeps_owed_updates() {
        let (_dir, store) = store();
        let env = Fake::with_docs(&["repo:docs/a.md"]);
        apply(&store, &env, &params("register", "docs/a.md", "k1", None)).unwrap();
        store.owe_update("p", "repo:docs/a.md", "o", "directive:D-1", "stale").unwrap();
        apply(&store, &env, &params("unregister", "docs/a.md", "k2", None)).unwrap();
        let rows = store.ledger("p").rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pending_deltas.len(), 1);
    }
}
