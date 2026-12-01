//! The "dreaming" pass of the doc synchronizer: check what workers claimed
//! against the repository, and promote friction that keeps recurring into
//! `.mast/artifacts/<project>/project-memory.md`.
//!
//! Nothing here calls a model or runs git. Inputs are plain structs and a
//! [`Verifier`] answers every question about the repository and build logs, so
//! a test needs neither. The memory file is written atomically and stays
//! within [`MAX_MEMORY_LINES`] lines and [`MAX_MEMORY_BYTES`] bytes. A pass
//! takes the project's single-flight lock, writes the file first and records
//! its proposals second, so a crash between the two repeats the same pass.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{LivingDocStore, is_inventoried_repo_doc};

pub const MAX_MEMORY_LINES: usize = 200;
pub const MAX_MEMORY_BYTES: usize = 8 * 1024;
const MAX_RULE_TEXT_CHARS: usize = 400;
const HEADER: &str = "# Project memory\n\nRules promoted from friction that was verified. One entry per line: \
                      rule_id | scope_glob | rule_text | verified_by\n\n";

/// What started the pass. A later caller (an idle build wait) adds no code here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Trigger {
    WaveBoundary,
    ContextFlush,
    IdleWait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoteSource {
    /// A worker's reported `docDeltaPaths`.
    WorkerDelta,
    /// A `TaskCheckpoint` note.
    Checkpoint,
}

/// What a worker or checkpoint claims about its change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub work_item_id: String,
    pub provider: String,
    pub source: NoteSource,
    pub paths: Vec<String>,
    pub claim: String,
    /// The claim says tests passed; `build_job` must then show a passing log.
    pub claims_tests_passed: bool,
    pub build_job: Option<String>,
}

/// One worker's report of friction with a tool or script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrictionRecord {
    pub provider: String,
    pub tool_or_script: String,
    pub text: String,
    pub scope_glob: String,
    /// A commit SHA or test name that shows the rule is real.
    pub verified_by: String,
}

/// Answers about the repository and the build logs.
pub trait Verifier {
    /// The paths the work item changed, or `None` when it is unknown,
    /// archived or deleted.
    fn changed_paths(&self, work_item_id: &str, source: NoteSource) -> Option<BTreeSet<String>>;
    /// Whether the build job's log shows success; `None` when there is no log.
    fn build_passed(&self, job: &str) -> Option<bool>;
    fn sha_exists(&self, sha: &str) -> bool;
    fn test_exists(&self, name: &str) -> bool;
}

fn verifies(verifier: &dyn Verifier, by: &str) -> bool {
    !by.is_empty() && (verifier.sha_exists(by) || verifier.test_exists(by))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedNote {
    pub work_item_id: String,
    pub claim: String,
    pub paths: Vec<String>,
    pub corrected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub rule_id: String,
    pub tool_or_script: String,
    pub scope_glob: String,
    pub rule_text: String,
    pub providers: Vec<String>,
}

/// The last pass, kept in the ledger for the hand-off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DreamRecord {
    pub rejected_notes: u32,
    pub ignored_notes: u32,
    pub memory_entries: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DreamOutcome {
    pub trigger: Trigger,
    pub verified: Vec<VerifiedNote>,
    pub rejected: u32,
    pub ignored: u32,
    pub memory_entries: u32,
    pub memory_dropped: u32,
    /// Proposals not recorded by an earlier pass.
    pub proposals: Vec<Proposal>,
}

/// Seams for tests: called after the temporary file is complete and after the
/// rename. An error stops the pass at that point.
#[derive(Default, Clone, Copy)]
pub struct DreamHooks<'a> {
    pub before_rename: Option<&'a dyn Fn() -> Result<(), String>>,
    pub after_rename: Option<&'a dyn Fn() -> Result<(), String>>,
}

pub struct DreamInputs<'a> {
    pub notes: &'a [Note],
    pub friction: &'a [FrictionRecord],
}

/// `<root>/.mast/artifacts/<project>/project-memory.md`.
pub fn project_memory_path(root: &Path, project: &str) -> Result<PathBuf, String> {
    if project.is_empty() || project.contains(['/', '\\']) || project == "." || project == ".." {
        return Err(format!("not a project name: {project:?}"));
    }
    Ok(root.join(".mast/artifacts").join(project).join("project-memory.md"))
}

pub fn rule_id(scope_glob: &str, rule_text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(scope_glob.as_bytes());
    hasher.update([0]);
    hasher.update(rule_text.as_bytes());
    hasher.finalize().iter().take(6).map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    rule_id: String,
    scope_glob: String,
    rule_text: String,
    verified_by: String,
}

impl Entry {
    fn line(&self) -> String {
        format!("- {} | {} | {} | {}\n", self.rule_id, self.scope_glob, self.rule_text, self.verified_by)
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ").replace('|', "/");
    flat.chars().take(limit).collect()
}

fn parse_memory(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|line| line.strip_prefix("- "))
        .filter_map(|rest| {
            let mut parts = rest.splitn(4, " | ");
            Some(Entry {
                rule_id: parts.next()?.to_owned(),
                scope_glob: parts.next()?.to_owned(),
                rule_text: parts.next()?.to_owned(),
                verified_by: parts.next()?.to_owned(),
            })
        })
        .collect()
}

#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Stats {
    providers: usize,
    occurrences: usize,
}

struct Group {
    entry: Entry,
    stats: Stats,
    providers: Vec<String>,
    tool: String,
}

fn group_friction(friction: &[FrictionRecord], verifier: &dyn Verifier) -> Vec<Group> {
    let mut by_tool: BTreeMap<&str, Vec<&FrictionRecord>> = BTreeMap::new();
    for record in friction {
        if !record.tool_or_script.trim().is_empty() && verifies(verifier, &record.verified_by) {
            by_tool.entry(record.tool_or_script.trim()).or_default().push(record);
        }
    }
    let mut groups = Vec::new();
    for (tool, records) in by_tool {
        if records.len() < 2 {
            continue;
        }
        let text = records.iter().map(|r| one_line(&r.text, MAX_RULE_TEXT_CHARS)).min().unwrap_or_default();
        let scope = records.iter().map(|r| one_line(&r.scope_glob, 120)).min().unwrap_or_default();
        let by = records.iter().map(|r| one_line(&r.verified_by, 120)).min().unwrap_or_default();
        let providers: BTreeSet<String> = records
            .iter()
            .map(|r| r.provider.trim().to_owned())
            .filter(|provider| !provider.is_empty())
            .collect();
        groups.push(Group {
            entry: Entry { rule_id: rule_id(&scope, &text), scope_glob: scope, rule_text: text, verified_by: by },
            stats: Stats { providers: providers.len(), occurrences: records.len() },
            providers: providers.into_iter().collect(),
            tool: tool.to_owned(),
        });
    }
    groups
}

fn verify_notes(notes: &[Note], verifier: &dyn Verifier) -> (Vec<VerifiedNote>, u32, u32) {
    let mut sorted: Vec<&Note> = notes.iter().collect();
    let key = |n: &Note| {
        (n.work_item_id.clone(), n.source, n.claim.clone(), n.paths.clone(), n.provider.clone(), n.claims_tests_passed, n.build_job.clone())
    };
    sorted.sort_by_key(|note| key(note));
    sorted.dedup();
    let (mut verified, mut rejected, mut ignored) = (Vec::new(), 0, 0);
    for note in sorted {
        let Some(diff) = verifier.changed_paths(&note.work_item_id, note.source) else {
            ignored += 1;
            continue;
        };
        if note.claims_tests_passed
            && note.build_job.as_deref().and_then(|job| verifier.build_passed(job)) != Some(true)
        {
            rejected += 1;
            continue;
        }
        let kept: Vec<String> = note.paths.iter().filter(|path| diff.contains(*path)).cloned().collect();
        if kept.is_empty() {
            rejected += 1;
            continue;
        }
        verified.push(VerifiedNote {
            work_item_id: note.work_item_id.clone(),
            claim: note.claim.clone(),
            corrected: kept.len() != note.paths.len(),
            paths: kept,
        });
    }
    (verified, rejected, ignored)
}

/// Existing entries that still verify, plus new groups, ranked and capped.
/// Returns the file text, the entry count and how many were dropped.
fn build_memory(existing: Vec<Entry>, groups: &[Group], verifier: &dyn Verifier) -> (String, u32, u32) {
    let mut entries: BTreeMap<String, (Stats, Entry)> = BTreeMap::new();
    for entry in existing {
        if verifies(verifier, &entry.verified_by) {
            entries.insert(entry.rule_id.clone(), (Stats::default(), entry));
        }
    }
    for group in groups {
        match entries.get_mut(&group.entry.rule_id) {
            Some(slot) => slot.0 = group.stats,
            None => {
                entries.insert(group.entry.rule_id.clone(), (group.stats, group.entry.clone()));
            }
        }
    }
    let mut ranked: Vec<(Stats, Entry)> = entries.into_values().collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.rule_id.cmp(&b.1.rule_id)));
    let mut text = HEADER.to_owned();
    let mut lines = text.lines().count();
    let (mut kept, mut dropped) = (0u32, 0u32);
    for (_, entry) in ranked {
        let line = entry.line();
        if lines < MAX_MEMORY_LINES && text.len() + line.len() <= MAX_MEMORY_BYTES {
            text.push_str(&line);
            lines += 1;
            kept += 1;
        } else {
            dropped += 1;
        }
    }
    (text, kept, dropped)
}

/// Replace `path` with `bytes`: a temporary file in the same directory, then a
/// rename. `before_rename` runs once the temporary file is complete.
pub fn write_atomic(
    path: &Path,
    bytes: &[u8],
    before_rename: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<(), String> {
    let fail = |error: &dyn std::fmt::Display| format!("project memory {}: {error}", path.display());
    let dir = path.parent().ok_or_else(|| fail(&"no parent directory"))?;
    std::fs::create_dir_all(dir).map_err(|error| fail(&error))?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|error| fail(&error))?;
    file.write_all(bytes).map_err(|error| fail(&error))?;
    file.as_file().sync_all().map_err(|error| fail(&error))?;
    if let Some(hook) = before_rename {
        hook()?;
    }
    file.persist(path).map_err(|error| fail(&error))?;
    Ok(())
}

fn project_lock(project: &str) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<BTreeMap<String, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());
    let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    locks.entry(project.to_owned()).or_default().clone()
}

/// Run one pass. Only one pass runs per project at a time; another trigger
/// waits and then runs on the state the first left.
pub fn dream(
    store: &LivingDocStore,
    project: &str,
    memory_path: &Path,
    trigger: Trigger,
    inputs: &DreamInputs<'_>,
    verifier: &dyn Verifier,
    hooks: &DreamHooks<'_>,
) -> Result<DreamOutcome, String> {
    let lock = project_lock(project);
    let _flight = lock.lock().unwrap_or_else(PoisonError::into_inner);

    let (verified, rejected, ignored) = verify_notes(inputs.notes, verifier);
    let groups = group_friction(inputs.friction, verifier);
    let existing = match std::fs::read_to_string(memory_path) {
        Ok(text) => parse_memory(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("project memory {}: {error}", memory_path.display())),
    };
    let (text, memory_entries, memory_dropped) = build_memory(existing, &groups, verifier);
    if std::fs::read_to_string(memory_path).ok().as_deref() != Some(text.as_str()) {
        write_atomic(memory_path, text.as_bytes(), hooks.before_rename)?;
    }
    if let Some(hook) = hooks.after_rename {
        hook()?;
    }

    let recorded: BTreeSet<String> = store.ledger(project).proposed_rules.into_iter().collect();
    let proposals: Vec<Proposal> = groups
        .iter()
        .filter(|group| group.stats.providers >= 2 && !recorded.contains(&group.entry.rule_id))
        .map(|group| Proposal {
            rule_id: group.entry.rule_id.clone(),
            tool_or_script: group.tool.clone(),
            scope_glob: group.entry.scope_glob.clone(),
            rule_text: group.entry.rule_text.clone(),
            providers: group.providers.clone(),
        })
        .collect();

    // Owed updates first: they dedupe by key, so a failure here repeats the whole pass,
    // and the proposals are only recorded once everything else has succeeded.
    for note in &verified {
        let mut claim = Sha256::new();
        claim.update(note.claim.as_bytes());
        let claim: String = claim.finalize().iter().take(4).map(|byte| format!("{byte:02x}")).collect();
        for path in note.paths.iter().filter(|path| is_inventoried_repo_doc(path)) {
            store.owe_update(
                project,
                &format!("repo:{path}"),
                &note.work_item_id,
                &format!("dream:{}:{claim}", note.work_item_id),
                &one_line(&note.claim, 200),
            )?;
        }
    }
    store.update(project, |ledger| {
        for proposal in &proposals {
            if !ledger.proposed_rules.contains(&proposal.rule_id) {
                ledger.proposed_rules.push(proposal.rule_id.clone());
            }
        }
        ledger.last_dream = Some(DreamRecord { rejected_notes: rejected, ignored_notes: ignored, memory_entries });
    })?;
    Ok(DreamOutcome { trigger, verified, rejected, ignored, memory_entries, memory_dropped, proposals })
}

/// The hand-off lines about the last pass, or `None` when there was none.
pub fn render_dream_section(record: Option<&DreamRecord>, memory_pointer: &str) -> Option<String> {
    let record = record?;
    Some(format!(
        "Doc dreaming: {} note(s) rejected, {} ignored; {} rule(s) in {memory_pointer}.\n",
        record.rejected_notes, record.ignored_notes, record.memory_entries
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct Fake {
        diffs: BTreeMap<String, BTreeSet<String>>,
        logs: BTreeMap<String, bool>,
        shas: BTreeSet<String>,
        tests: BTreeSet<String>,
    }

    impl Verifier for Fake {
        fn changed_paths(&self, id: &str, _: NoteSource) -> Option<BTreeSet<String>> {
            self.diffs.get(id).cloned()
        }
        fn build_passed(&self, job: &str) -> Option<bool> {
            self.logs.get(job).copied()
        }
        fn sha_exists(&self, sha: &str) -> bool {
            self.shas.contains(sha)
        }
        fn test_exists(&self, name: &str) -> bool {
            self.tests.contains(name)
        }
    }

    fn fake() -> Fake {
        let mut fake = Fake::default();
        fake.diffs.insert("w1".into(), ["docs/mcp.md".to_owned(), "crates/a.rs".to_owned()].into());
        fake.logs.insert("job-ok".into(), true);
        fake.logs.insert("job-bad".into(), false);
        fake.shas.insert("abc123".into());
        fake.tests.insert("a::b::c".into());
        fake
    }

    fn note(paths: &[&str], claim: &str) -> Note {
        Note {
            work_item_id: "w1".into(),
            provider: "claude".into(),
            source: NoteSource::WorkerDelta,
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            claim: claim.into(),
            claims_tests_passed: false,
            build_job: None,
        }
    }

    fn friction(provider: &str, tool: &str, text: &str) -> FrictionRecord {
        FrictionRecord {
            provider: provider.into(),
            tool_or_script: tool.into(),
            text: text.into(),
            scope_glob: "crates/**".into(),
            verified_by: "abc123".into(),
        }
    }

    struct Env {
        _dir: tempfile::TempDir,
        store: LivingDocStore,
        memory: PathBuf,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let store = LivingDocStore::open(&dir.path().join("ledger")).unwrap();
        let memory = project_memory_path(dir.path(), "p").unwrap();
        Env { _dir: dir, store, memory }
    }

    fn run(
        env: &Env,
        notes: &[Note],
        friction: &[FrictionRecord],
        verifier: &Fake,
        hooks: &DreamHooks<'_>,
    ) -> Result<DreamOutcome, String> {
        dream(&env.store, "p", &env.memory, Trigger::WaveBoundary, &DreamInputs { notes, friction }, verifier, hooks)
    }

    fn two_providers() -> Vec<FrictionRecord> {
        vec![
            friction("claude", "build_wait", "build_wait times out"),
            friction("codex", "build_wait", "build_wait hangs"),
        ]
    }

    #[test]
    fn a_seeded_false_note_is_rejected_and_a_repeated_rule_is_promoted_within_the_caps() {
        let env = env();
        let notes = [note(&["docs/other.md"], "updated other"), note(&["docs/mcp.md"], "updated mcp")];
        let outcome = run(&env, &notes, &two_providers(), &fake(), &DreamHooks::default()).unwrap();
        assert_eq!((outcome.rejected, outcome.verified.len()), (1, 1));
        let text = std::fs::read_to_string(&env.memory).unwrap();
        assert!(text.contains("build_wait hangs") || text.contains("build_wait times out"));
        assert!(!text.contains("other.md"));
        assert!(text.lines().count() <= MAX_MEMORY_LINES && text.len() <= MAX_MEMORY_BYTES);
        assert_eq!(outcome.proposals.len(), 1);
        assert_eq!(env.store.delta_keys("p", "repo:docs/mcp.md").len(), 1);
    }

    #[test]
    fn a_note_is_corrected_to_the_diff_and_unverifiable_ones_are_dropped() {
        let env = env();
        let mut tested = note(&["docs/mcp.md"], "tests pass");
        tested.claims_tests_passed = true;
        let mut no_log = tested.clone();
        no_log.claim = "tests pass, no log".into();
        tested.build_job = Some("job-bad".into());
        let mut good = note(&["docs/mcp.md"], "tests pass, good log");
        good.claims_tests_passed = true;
        good.build_job = Some("job-ok".into());
        let mut gone = note(&["docs/mcp.md"], "archived");
        gone.work_item_id = "w-gone".into();
        let partial = note(&["docs/mcp.md", "docs/missing.md"], "partial");
        let mut checkpoint = note(&["crates/zzz.rs"], "checkpoint lies");
        checkpoint.source = NoteSource::Checkpoint;
        let outcome = run(&env, &[tested, no_log, good, gone, partial, checkpoint], &[], &fake(), &DreamHooks::default()).unwrap();
        assert_eq!((outcome.rejected, outcome.ignored), (3, 1));
        let corrected: Vec<_> = outcome.verified.iter().map(|n| (n.claim.as_str(), n.corrected, n.paths.len())).collect();
        assert_eq!(corrected, [("partial", true, 1), ("tests pass, good log", false, 1)]);
    }

    #[test]
    fn the_same_inputs_in_any_order_give_the_same_memory_and_no_second_proposal() {
        let env = env();
        let mut records = two_providers();
        let first = run(&env, &[], &records, &fake(), &DreamHooks::default()).unwrap();
        let bytes = std::fs::read(&env.memory).unwrap();
        records.reverse();
        let second = run(&env, &[], &records, &fake(), &DreamHooks::default()).unwrap();
        assert_eq!(std::fs::read(&env.memory).unwrap(), bytes);
        assert_eq!((first.proposals.len(), second.proposals.len()), (1, 0));
        assert_eq!(env.store.ledger("p").proposed_rules.len(), 1);
        // The same delta twice is one delta.
        let notes = [note(&["docs/mcp.md"], "updated mcp")];
        run(&env, &notes, &[], &fake(), &DreamHooks::default()).unwrap();
        run(&env, &notes, &[], &fake(), &DreamHooks::default()).unwrap();
        assert_eq!(env.store.delta_keys("p", "repo:docs/mcp.md").len(), 1);
    }

    #[test]
    fn a_proposal_needs_two_providers_on_the_same_tool() {
        let env = env();
        let one = [friction("claude", "build_wait", "slow"), friction("claude", "build_wait", "slow again")];
        let outcome = run(&env, &[], &one, &fake(), &DreamHooks::default()).unwrap();
        assert!(outcome.proposals.is_empty());
        assert_eq!(outcome.memory_entries, 1, "a repeat from one provider is still memory");
        let env = self::env();
        let different = [friction("claude", "build_wait", "it hangs"), friction("codex", "build_enqueue", "it hangs")];
        let outcome = run(&env, &[], &different, &fake(), &DreamHooks::default()).unwrap();
        assert!(outcome.proposals.is_empty() && outcome.memory_entries == 0);
        let env = self::env();
        assert_eq!(run(&env, &[], &two_providers(), &fake(), &DreamHooks::default()).unwrap().proposals.len(), 1);
    }

    #[test]
    fn an_entry_whose_proof_is_gone_is_dropped_on_the_next_pass() {
        let env = env();
        run(&env, &[], &two_providers(), &fake(), &DreamHooks::default()).unwrap();
        assert!(std::fs::read_to_string(&env.memory).unwrap().contains("abc123"));
        let mut rebased = fake();
        rebased.shas.clear();
        let outcome = run(&env, &[], &[], &rebased, &DreamHooks::default()).unwrap();
        assert_eq!(outcome.memory_entries, 0);
        assert!(!std::fs::read_to_string(&env.memory).unwrap().contains("abc123"));
        // A kept entry is unchanged after a restart.
        run(&env, &[], &two_providers(), &fake(), &DreamHooks::default()).unwrap();
        let bytes = std::fs::read(&env.memory).unwrap();
        run(&env, &[], &[], &fake(), &DreamHooks::default()).unwrap();
        assert_eq!(std::fs::read(&env.memory).unwrap(), bytes);
        // Friction proved by a test name counts; one proved by nothing does not.
        let mut by_test = two_providers();
        by_test.iter_mut().for_each(|r| r.verified_by = "a::b::c".into());
        by_test.push(friction("claude", "other", "x"));
        by_test.push(friction("codex", "other", "x"));
        by_test.last_mut().unwrap().verified_by = "nope".into();
        let env = self::env();
        assert_eq!(run(&env, &[], &by_test, &fake(), &DreamHooks::default()).unwrap().memory_entries, 1);
    }

    #[test]
    fn cancellation_before_the_rename_leaves_the_old_file() {
        let env = env();
        run(&env, &[], &two_providers(), &fake(), &DreamHooks::default()).unwrap();
        let old = std::fs::read(&env.memory).unwrap();
        let mut more = two_providers();
        more.push(friction("claude", "run_command", "denied"));
        more.push(friction("codex", "run_command", "denied too"));
        let cancel = || Err("cancelled".to_owned());
        let hooks = DreamHooks { before_rename: Some(&cancel), after_rename: None };
        assert!(run(&env, &[], &more, &fake(), &hooks).is_err());
        assert_eq!(std::fs::read(&env.memory).unwrap(), old);
        let stray: Vec<_> = std::fs::read_dir(env.memory.parent().unwrap()).unwrap().flatten().collect();
        assert_eq!(stray.len(), 1, "no temporary file is left");
        run(&env, &[], &more, &fake(), &DreamHooks::default()).unwrap();
        assert_ne!(std::fs::read(&env.memory).unwrap(), old);
    }

    #[test]
    fn a_crash_after_the_rename_records_the_proposal_once_on_the_next_pass() {
        let env = env();
        let crash = || Err("crashed".to_owned());
        let hooks = DreamHooks { before_rename: None, after_rename: Some(&crash) };
        assert!(run(&env, &[], &two_providers(), &fake(), &hooks).is_err());
        let bytes = std::fs::read(&env.memory).unwrap();
        assert!(env.store.ledger("p").proposed_rules.is_empty());
        let outcome = run(&env, &[], &two_providers(), &fake(), &DreamHooks::default()).unwrap();
        assert_eq!(std::fs::read(&env.memory).unwrap(), bytes);
        assert_eq!(outcome.proposals.len(), 1);
        assert_eq!(env.store.ledger("p").proposed_rules.len(), 1);
    }

    #[test]
    fn the_memory_stays_within_200_lines_and_8_kb_whichever_binds_first() {
        let long = "x".repeat(MAX_RULE_TEXT_CHARS * 3);
        let many: Vec<FrictionRecord> = (0..300)
            .flat_map(|i| {
                let tool = format!("tool{i:03}");
                [friction("claude", &tool, &format!("short {tool}")), friction("codex", &tool, &format!("short {tool}"))]
            })
            .collect();
        let env = env();
        let outcome = run(&env, &[], &many, &fake(), &DreamHooks::default()).unwrap();
        let text = std::fs::read_to_string(&env.memory).unwrap();
        assert!(text.lines().count() <= MAX_MEMORY_LINES && text.len() <= MAX_MEMORY_BYTES);
        assert!(outcome.memory_dropped > 0 && outcome.memory_entries + outcome.memory_dropped == 300);
        assert!(text.lines().all(|line| line.starts_with("- ") || !line.contains(" | ") || line.starts_with("Rules")));
        let bulky: Vec<FrictionRecord> = (0..60)
            .flat_map(|i| {
                let tool = format!("tool{i:03}");
                [friction("claude", &tool, &format!("{tool} {long}")), friction("codex", &tool, &format!("{tool} {long}"))]
            })
            .collect();
        let env = self::env();
        run(&env, &[], &bulky, &fake(), &DreamHooks::default()).unwrap();
        let text = std::fs::read_to_string(&env.memory).unwrap();
        assert!(text.len() <= MAX_MEMORY_BYTES && text.ends_with('\n'), "whole entries only");
        assert!(text.lines().count() < MAX_MEMORY_LINES, "the byte cap bound first");
    }

    #[test]
    fn two_triggers_at_once_produce_one_pass_worth_of_output() {
        let env = env();
        let records = two_providers();
        let fake = fake();
        let outcomes = std::thread::scope(|scope| {
            let handles: Vec<_> = [Trigger::WaveBoundary, Trigger::ContextFlush]
                .into_iter()
                .map(|trigger| {
                    let (env, records, fake) = (&env, &records, &fake);
                    scope.spawn(move || {
                        dream(&env.store, "p", &env.memory, trigger, &DreamInputs { notes: &[], friction: records }, fake, &DreamHooks::default())
                            .unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!(outcomes.iter().map(|o| o.proposals.len()).sum::<usize>(), 1);
        assert_eq!(env.store.ledger("p").proposed_rules.len(), 1);
    }

    #[test]
    fn the_hand_off_section_reports_the_last_pass() {
        assert_eq!(render_dream_section(None, "m"), None);
        let record = DreamRecord { rejected_notes: 2, ignored_notes: 1, memory_entries: 5 };
        assert_eq!(
            render_dream_section(Some(&record), ".mast/artifacts/p/project-memory.md").unwrap(),
            "Doc dreaming: 2 note(s) rejected, 1 ignored; 5 rule(s) in .mast/artifacts/p/project-memory.md.\n"
        );
        assert!(project_memory_path(Path::new("/r"), "../x").is_err());
        assert!(project_memory_path(Path::new("/r"), "p").unwrap().ends_with("p/project-memory.md"));
    }
}
