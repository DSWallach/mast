//! Host-local record of the approval rules the engine's `propose_approval_rule` tool proposed.
//!
//! A rule card is trusted because of a marker an agent can write as text. This ledger is the
//! check the marker cannot be: only the tool records an entry, and only on the Space's host, in
//! a file that is not synced and that no tool or registry write reaches. Accepting a card saves
//! its rule only when the host finds an entry for the rule's id whose chat and fingerprint match
//! what is being saved. The file is plain unsigned JSON in the engine data directory, so it
//! defends against cards forged through tools and the registry, not against an agent that can
//! edit files on the host.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mast_proto::work_outline::{ApprovalRule, ApprovalRuleHarness};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Entries older than this are dropped when a new one is recorded. A card left open longer than
/// this is refused at Accept and the agent must propose the rule again.
const KEEP_MS: i64 = 30 * 24 * 3_600_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    space_id: String,
    chat_id: String,
    fingerprint: String,
    created_at: i64,
}

#[derive(Default)]
pub(crate) struct ProposalLedger {
    path: Mutex<Option<PathBuf>>,
    /// Keyed by the rule id the card's Accept derives from its request id.
    entries: Mutex<BTreeMap<String, Entry>>,
    /// Why the file on disk could not be read. While set, nothing is written over that file, so
    /// its contents stay for the user to repair or move aside.
    unreadable: Mutex<Option<String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What reading the ledger file found.
enum Loaded {
    Entries(BTreeMap<String, Entry>),
    Unreadable(String),
}

fn load(path: &Path) -> Loaded {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<BTreeMap<String, Entry>>(&bytes) {
            Ok(entries) => Loaded::Entries(entries),
            Err(error) => Loaded::Unreadable(format!("it is not valid ({error})")),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Loaded::Entries(BTreeMap::new()),
        Err(error) => Loaded::Unreadable(format!("it could not be read ({error})")),
    }
}

impl ProposalLedger {
    /// Reads the file if there is one and keeps writing there. A file that cannot be read leaves
    /// the ledger empty, which refuses every card (it fails closed), and is never overwritten:
    /// [`Self::record`] refuses with an error that names the file until it is repaired or moved.
    pub(crate) fn open(&self, path: PathBuf) {
        match load(&path) {
            Loaded::Entries(entries) => {
                *lock(&self.entries) = entries;
                *lock(&self.unreadable) = None;
            }
            Loaded::Unreadable(why) => {
                tracing::warn!(%why, path = %path.display(), "the approval proposal ledger is unreadable and was left untouched; no rule can be proposed until it is repaired or moved aside");
                *lock(&self.entries) = BTreeMap::new();
                *lock(&self.unreadable) = Some(why);
            }
        }
        *lock(&self.path) = Some(path);
    }

    /// Whether a proposal can be recorded. An unreadable file is read again first, so a user who
    /// repaired or moved it aside can propose again without restarting.
    pub(crate) fn ready(&self) -> Result<(), String> {
        let Some(why) = lock(&self.unreadable).clone() else { return Ok(()) };
        let path = lock(&self.path).clone();
        if let Some(path) = path.as_deref() {
            if let Loaded::Entries(entries) = load(path) {
                *lock(&self.entries) = entries;
                *lock(&self.unreadable) = None;
                return Ok(());
            }
            return Err(format!(
                "The approval proposal ledger {} was left untouched because {why}. Repair it or move it aside, then propose the rule again; no restart is needed",
                path.display()
            ));
        }
        Err(format!("The approval proposal ledger was left untouched because {why}"))
    }

    pub(crate) fn record(&self, rule_id: &str, space_id: &str, chat_id: &str, fingerprint: String, now_ms: i64) -> Result<(), String> {
        self.ready()?;
        let mut entries = lock(&self.entries);
        entries.retain(|_, entry| now_ms.saturating_sub(entry.created_at) < KEEP_MS);
        entries.insert(rule_id.to_owned(), Entry { space_id: space_id.to_owned(), chat_id: chat_id.to_owned(), fingerprint, created_at: now_ms });
        if let Some(path) = lock(&self.path).as_deref() {
            if let Err(error) = persist(path, &entries) {
                // The entry still serves this run; after a restart the card is refused and must be proposed again.
                tracing::warn!(%error, "could not save the approval proposal ledger");
            }
        }
        Ok(())
    }

    /// An entry older than thirty days no longer verifies, even before another proposal prunes it.
    pub(crate) fn verify(&self, rule_id: &str, space_id: &str, chat_id: &str, fingerprint: &str, now_ms: i64) -> bool {
        lock(&self.entries).get(rule_id).is_some_and(|entry| {
            entry.space_id == space_id && entry.chat_id == chat_id && entry.fingerprint == fingerprint
                && now_ms.saturating_sub(entry.created_at) < KEEP_MS
        })
    }
}

fn persist(path: &Path, entries: &BTreeMap<String, Entry>) -> std::io::Result<()> {
    crate::handoff_role_file::write_json(path, entries)
}

/// What a card shows and Accept saves, reduced to one value the tool and the host compute the
/// same way: label, harness, argv prefix, regex, checkout scope, executable path and pin, and the
/// environment assignments and isolated-home flag a proposal never carries.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fingerprint(
    label: &str,
    harness: ApprovalRuleHarness,
    argv_prefix: &[String],
    command_regex: Option<&str>,
    cwd_scope: Option<&str>,
    executable: Option<(&str, Option<&str>)>,
    environment: &[String],
    require_isolated_home: bool,
) -> String {
    let canonical = serde_json::json!([
        label, harness, argv_prefix, command_regex, cwd_scope, executable.map(|(path, _)| path), executable.and_then(|(_, sha)| sha),
        environment, require_isolated_home,
    ]);
    Sha256::digest(canonical.to_string().as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn rule_fingerprint(rule: &ApprovalRule) -> String {
    let constraints = rule.constraints.as_ref();
    let executable = constraints.and_then(|policy| policy.repository_executable.as_ref());
    fingerprint(
        &rule.label, rule.harness, &rule.argv_prefix, rule.command_regex.as_deref(), rule.cwd_scope.as_deref(),
        executable.map(|script| (script.path.as_str(), script.sha256.as_deref())),
        constraints.and_then(|policy| policy.environment.as_deref()).unwrap_or_default(), rule.require_isolated_home,
    )
}

/// Whether `new` differs from `current` only in the fields a toggle or a hit count changes.
/// Saving such a rule again adds nothing a proposal had to vouch for.
pub(crate) fn same_material(current: &ApprovalRule, new: &ApprovalRule) -> bool {
    let normal = |rule: &ApprovalRule| {
        let mut rule = rule.clone();
        rule.enabled = true;
        rule.hit_count = 0;
        rule.last_used_at = None;
        // No constraints, none with no environment, and an empty environment are one thing.
        if let Some(constraints) = rule.constraints.as_mut() {
            if constraints.environment.as_ref().is_some_and(Vec::is_empty) { constraints.environment = None; }
        }
        if rule.constraints.as_ref().is_some_and(|constraints| constraints.environment.is_none() && constraints.repository_executable.is_none()) {
            rule.constraints = None;
        }
        rule
    };
    normal(current) == normal(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(label: &str) -> ApprovalRule {
        serde_json::from_value(serde_json::json!({
            "id": "r1", "label": label, "createdBy": "agent:chat", "harness": "codex", "enabled": true,
            "argvPrefix": ["cargo", "test"], "commandRegex": null, "cwdScope": "/x",
        })).unwrap()
    }

    #[test]
    fn an_entry_verifies_only_for_its_space_chat_and_exact_rule() {
        let ledger = ProposalLedger::default();
        let fingerprint = rule_fingerprint(&rule("Tests"));
        ledger.record("r1", "space", "chat", fingerprint.clone(), 1_000).unwrap();
        assert!(ledger.verify("r1", "space", "chat", &fingerprint, 3_000));
        assert!(!ledger.verify("r2", "space", "chat", &fingerprint, 3_000), "another rule id");
        assert!(!ledger.verify("r1", "other", "chat", &fingerprint, 3_000), "another space");
        assert!(!ledger.verify("r1", "space", "forger", &fingerprint, 3_000), "another chat");
        assert!(!ledger.verify("r1", "space", "chat", &rule_fingerprint(&rule("Changed")), 3_000), "a changed rule");
        assert!(ledger.verify("r1", "space", "chat", &fingerprint, 1_000 + KEEP_MS - 1));
        assert!(!ledger.verify("r1", "space", "chat", &fingerprint, 1_000 + KEEP_MS), "thirty days old, though nothing pruned it");
        // A new proposal for the same card replaces the entry: the old rule no longer verifies.
        let changed = rule_fingerprint(&rule("Changed"));
        ledger.record("r1", "space", "chat", changed.clone(), 2_000).unwrap();
        assert!(ledger.verify("r1", "space", "chat", &changed, 3_000) && !ledger.verify("r1", "space", "chat", &fingerprint, 3_000));
    }

    #[test]
    fn the_fingerprint_covers_every_field_a_card_shows_and_the_ones_it_cannot() {
        let base = rule("Tests");
        let same = rule_fingerprint(&base);
        let mut changed: Vec<ApprovalRule> = Vec::new();
        let edits: [fn(&mut ApprovalRule); 7] = [
            |rule: &mut ApprovalRule| rule.argv_prefix.push("--all".into()),
            |rule: &mut ApprovalRule| rule.command_regex = Some("^cargo test$".into()),
            |rule: &mut ApprovalRule| rule.cwd_scope = Some("/y".into()),
            |rule: &mut ApprovalRule| rule.harness = ApprovalRuleHarness::ClaudeCode,
            |rule: &mut ApprovalRule| rule.require_isolated_home = true,
            |rule: &mut ApprovalRule| rule.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints { environment: Some(vec!["A=1".into()]), repository_executable: None }),
            |rule: &mut ApprovalRule| rule.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints {
                environment: Some(vec![]),
                repository_executable: Some(mast_proto::work_outline::RepositoryApprovalExecutable { path: "run.sh".into(), sha256: Some("a".repeat(64)) }),
            }),
        ];
        for edit in edits {
            let mut rule = base.clone();
            edit(&mut rule);
            changed.push(rule);
        }
        for rule in &changed { assert_ne!(rule_fingerprint(rule), same, "{rule:?}"); }
        let mut digests: Vec<String> = changed.iter().map(rule_fingerprint).collect();
        digests.sort();
        digests.dedup();
        assert_eq!(digests.len(), changed.len(), "each change is its own value");
        // No environment and an empty one are the same: a proposal never carries any.
        let mut empty = base.clone();
        empty.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints { environment: Some(vec![]), repository_executable: None });
        assert_eq!(rule_fingerprint(&empty), same);
    }

    #[test]
    fn a_toggle_or_hit_count_is_the_same_material_and_anything_else_is_not() {
        let base = rule("Tests");
        let mut toggled = base.clone();
        toggled.enabled = false;
        toggled.hit_count = 9;
        toggled.last_used_at = Some(5);
        assert!(same_material(&base, &toggled));
        // The saved form and the Accept form of an environment-free rule are the same material.
        let mut empty = base.clone();
        empty.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints { environment: Some(vec![]), repository_executable: None });
        assert!(same_material(&base, &empty) && same_material(&empty, &base));
        let mut with_env = base.clone();
        with_env.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints { environment: Some(vec!["A=1".into()]), repository_executable: None });
        assert!(!same_material(&base, &with_env));
        let mut relabeled = base.clone();
        relabeled.label = "Other".into();
        assert!(!same_material(&base, &relabeled));
        let mut created = base.clone();
        created.created_by = "agent:forger".into();
        assert!(!same_material(&base, &created));
    }

    #[test]
    fn entries_survive_a_restart_expire_after_thirty_days_and_a_bad_file_refuses_everything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approval-proposals.json");
        let first = ProposalLedger::default();
        first.open(path.clone());
        first.record("old", "space", "chat", "f1".into(), 1_000).unwrap();
        first.record("new", "space", "chat", "f2".into(), KEEP_MS + 2_000).unwrap();
        let second = ProposalLedger::default();
        second.open(path.clone());
        let now = KEEP_MS + 3_000;
        assert!(second.verify("new", "space", "chat", "f2", now), "reloaded from disk");
        assert!(!second.verify("old", "space", "chat", "f1", now), "dropped once older than thirty days");
        std::fs::write(&path, b"not json").unwrap();
        let third = ProposalLedger::default();
        third.open(path);
        assert!(!third.verify("new", "space", "chat", "f2", now), "a file that cannot be read verifies nothing");
        // Never opened: still works in memory for the run.
        let memory = ProposalLedger::default();
        memory.record("r", "space", "chat", "f".into(), 1).unwrap();
        assert!(memory.verify("r", "space", "chat", "f", 2));
    }

    #[test]
    fn an_unreadable_ledger_is_never_overwritten_and_recovers_once_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approval-proposals.json");
        let good = ProposalLedger::default();
        good.open(path.clone());
        good.record("kept", "space", "chat", "f1".into(), 1_000).unwrap();
        let before = std::fs::read(&path).unwrap();
        // A truncated file, as a crash mid-write or a bad edit would leave.
        let truncated = &before[..before.len() / 2];
        std::fs::write(&path, truncated).unwrap();
        let ledger = ProposalLedger::default();
        ledger.open(path.clone());
        let error = ledger.record("next", "space", "chat", "f2".into(), 2_000).unwrap_err();
        assert!(error.contains("approval-proposals.json") && error.contains("left untouched") && error.contains("move it aside"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), truncated, "the next proposal did not overwrite the file");
        assert!(ledger.ready().is_err() && !ledger.verify("next", "space", "chat", "f2", 2_000));
        // Moved aside: the next proposal starts a fresh ledger without a restart.
        let aside = dir.path().join("approval-proposals.bad");
        std::fs::rename(&path, &aside).unwrap();
        ledger.record("next", "space", "chat", "f2".into(), 2_000).unwrap();
        assert!(ledger.verify("next", "space", "chat", "f2", 3_000));
        assert_eq!(std::fs::read(&aside).unwrap(), truncated, "the moved file is intact");
        // Control: a readable ledger records and keeps what it had.
        let healthy = ProposalLedger::default();
        healthy.open(path.clone());
        assert!(healthy.ready().is_ok());
        healthy.record("later", "space", "chat", "f3".into(), 4_000).unwrap();
        assert!(healthy.verify("next", "space", "chat", "f2", 5_000) && healthy.verify("later", "space", "chat", "f3", 5_000));
    }

    #[test]
    fn a_ledger_that_cannot_be_read_as_a_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file belongs: reading fails with something other than NotFound.
        let path = dir.path().join("approval-proposals.json");
        std::fs::create_dir(&path).unwrap();
        let ledger = ProposalLedger::default();
        ledger.open(path.clone());
        assert!(ledger.record("r", "space", "chat", "f".into(), 1).unwrap_err().contains("could not be read"));
        assert!(path.is_dir());
        // A missing file is the normal first run, not an error.
        let fresh = ProposalLedger::default();
        fresh.open(dir.path().join("missing.json"));
        assert!(fresh.record("r", "space", "chat", "f".into(), 1).is_ok());
    }
}
