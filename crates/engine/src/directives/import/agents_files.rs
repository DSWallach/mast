//! Import Agents Files (T9; D-90, D-92, D-93, D-104).
//!
//! The engine reads a fixed, device-local list of agents files (below), splits
//! each into clauses, and hands the new clauses to one worker chat. The worker
//! has one tool, `import_propose`: for each clause it writes one condensed
//! proposal (D-86) at the clause's fixed target. Nothing is applied until the
//! user approves it (D-93):
//!
//! | Source                                   | Target (D-104, D-92)            |
//! |------------------------------------------|---------------------------------|
//! | `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md` | Mast-global instruction proposal |
//! | `CLAUDE.md`, `.claude/CLAUDE.md`, `AGENTS.md` in a Space (nested too) | Space-root instruction proposal |
//! | `.claude/rules/*.md`, Claude memory notes | proposed directive (`decision` unless the worker knows better) |
//! | `~/.claude/skills/*`, `<repo>/.claude/skills/*` | `userSkills` row, once approved |
//! | `hooks` in user and project `settings.json` | `userHooks` row, once approved |
//!
//! Instruction and directive proposals are reviewed where they live (Proposed
//! instructions; the Directive changes card). Skill and hook proposals live in
//! the device-local import ledger (`agents-import.json` in the data dir) until
//! the user approves one with `ReviewAgentsImport`.
//!
//! Idempotency: a clause is keyed by `(path, content hash)`. The ledger keeps
//! every key ever proposed, so a re-run proposes only spans whose hash is new,
//! and a rejected (or lapsed) span is never proposed again. Each record keeps
//! the text it proposed (its copy), so an approved span whose file was edited
//! since reads "source changed".

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mast_proto::agents_import::{
    AgentsFileKind, AgentsImportProposalView, ImportProposalState, ImportTargetKind, SkippedSource,
};
use mast_proto::directives::{
    DirectiveCopyKind, DirectiveKind, DirectiveScope, DirectiveSource, DirectiveStatus, DirectiveView,
    ProposeDirectiveParams, RecordDirectiveCopyParams, limits as directive_limits, roles as directive_roles,
    text_hash,
};
use mast_proto::user_config::{
    CreateUserHookParams, DeviceScope, HarnessScope, PutUserSkillParams, SkillFileInput, UpdateUserHookParams,
    UserConfigSource, UserHook,
};
use mast_proto::work_outline_instructions::mast_global_budget_error;
use mast_proto::work_outline_user_actions::{
    InstructionProposalOrigin, InstructionProposalStatus, InstructionProposalTarget, ProposalAction,
    ProposalTargetScope, ProposeWorkItemInstructionParams,
};
use mast_proto::{WorkItemStatus, WorkOutlineErrorCode, WorkOutlineMutation, derive_id};
use serde::{Deserialize, Serialize};

use crate::WorkspaceHost;
use crate::decision_suggestions::{ClassificationHints, ClauseInput, Placement, clause_subject};
use crate::work_outline::WorkOutlineService;

/// The device-local import ledger, in the engine data dir.
pub const LEDGER_FILE: &str = "agents-import.json";

/// Re-importing a skill or hook the user already has: `true` keeps the user's
/// `enabled` and `harnesses` (and a hook's `devices`) edits and updates only
/// the content; `false` resets them to the defaults of a fresh import.
///
/// PENDING CONFIRMATION (T9): flipping this constant is the whole
/// change. See `docs/internal/user-config.md` § Import.
pub const REIMPORT_KEEPS_USER_SETTINGS: bool = true;

/// The setting a re-import writes: the user's `kept` value, or the `fresh`
/// default, by [`REIMPORT_KEEPS_USER_SETTINGS`].
pub fn reimport_setting<T>(kept: T, fresh: T) -> T {
    if REIMPORT_KEEPS_USER_SETTINGS { kept } else { fresh }
}

/// Whether a Space's own `.claude/skills/*` and `.claude/settings.json`
/// hooks are proposed. They would become user-wide `userSkills`/`userHooks`
/// rows (those have no Space scope, so a repository's hook would run in every
/// Space's chats), so until that is decided they are skipped with a note.
pub const IMPORT_PROJECT_SKILLS_AND_HOOKS: bool = false;

/// Why approving one more Space-root directive would overflow a set: the
/// largest directive set (the Space root plus one project's directives) with
/// the pending agents-file imports and this one approved, against the
/// revision limit and the rendered block's limit. Flagged, never refused.
fn directive_set_limit_error(views: &[mast_proto::directives::DirectiveView]) -> Option<String> {
    use mast_proto::directives::{current_entries, limits::MAX_REVISION_ENTRIES};
    use mast_proto::directives_render::BLOCK_MAX_ENTRIES;
    let projects: BTreeSet<Option<&str>> =
        std::iter::once(None).chain(views.iter().map(|v| v.project_item_id.as_deref()).filter(Option::is_some)).collect();
    let largest = projects.into_iter().map(|p| current_entries(views, p).len()).max().unwrap_or(0);
    let pending = views.iter().filter(|v| v.is_pending_agents_file_import()).count();
    let total = largest + pending + 1;
    let limit = MAX_REVISION_ENTRIES.min(BLOCK_MAX_ENTRIES);
    (total > limit).then(|| {
        let over = if total > MAX_REVISION_ENTRIES {
            format!("over the {MAX_REVISION_ENTRIES} a set revision holds")
        } else {
            format!("over the {BLOCK_MAX_ENTRIES} the directive block shows in full")
        };
        format!("approving it with the pending imports would make a directive set {total} entries, {over}")
    })
}

/// How many skipped sources a run's item description lists by name; the
/// rest are a count, so the description stays inside the item limit.
pub const DESCRIBED_SKIPPED: usize = 10;

/// Append the skipped sources: their count, then the first
/// [`DESCRIBED_SKIPPED`] while they fit the description limit.
fn describe_skipped(description: &mut String, skipped: &[SkippedSource]) {
    if skipped.is_empty() {
        return;
    }
    // Room kept for the count line and the "and N more" line.
    let budget = mast_proto::work_outline::limits::MAX_DESCRIPTION_CHARS - 200;
    description.push_str(&format!("\n\n{} sources skipped:", skipped.len()));
    let mut shown = 0;
    for skip in skipped.iter().take(DESCRIBED_SKIPPED) {
        let line = format!("\n\n{}: {}", skip.note, skip.path);
        if description.chars().count() + line.chars().count() > budget {
            break;
        }
        description.push_str(&line);
        shown += 1;
    }
    if shown < skipped.len() {
        description.push_str(&format!("\n\nand {} more (listed in the import result)", skipped.len() - shown));
    }
}

/// The note a skipped project-level skill or hook carries.
pub const PROJECT_LEVEL_SKIPPED_NOTE: &str = "skipped: project-level hook/skill, pending a decision";

/// Directories walked below a Space folder for nested `CLAUDE.md`/`AGENTS.md`.
const MAX_WALK_DEPTH: usize = 8;
/// Agents files larger than this are not read.
const MAX_FILE_BYTES: u64 = 512 * 1024;
/// Clauses one scan returns.
const MAX_CLAUSES: usize = 2_000;
/// Clauses one worker prompt lists; a later run picks up the rest.
pub const MAX_PROMPT_CLAUSES: usize = 200;
/// Text of one clause shown in the worker prompt.
const MAX_PROMPT_TEXT_CHARS: usize = 2_000;
/// Skill limits (the `userSkills` store's own: per file, per skill, files).
const MAX_SKILL_FILE_BYTES: usize = 128 * 1024;
const MAX_SKILL_BYTES: usize = 1024 * 1024;
const MAX_SKILL_FILES: usize = 64;

/// A Space hosted on this device, as the scanner reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSpace {
    pub space_id: String,
    pub folder: PathBuf,
    /// The Space's Claude memory folders (the directive allowlist's roots).
    pub memory_roots: Vec<PathBuf>,
}

/// A skill folder's content, read at scan time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPayload {
    pub dir: PathBuf,
    pub name: String,
    pub description: String,
    /// `(relative path, content, executable)`, sorted by path.
    pub files: Vec<(String, String, bool)>,
    /// Why the skill cannot be stored as it is (a store limit, an unreadable
    /// file); the proposal is flagged, and approving it fails with this.
    pub problem: Option<String>,
}

/// One command hook of a `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HookPayload {
    /// Harness-neutral event (`preToolUse`).
    pub event: String,
    pub matcher: Option<String>,
    pub command: String,
    pub timeout_secs: Option<u32>,
    /// The command's place among identical commands (same event, matcher
    /// and command) in file order: only a tie-break, so inserting another
    /// hook never shifts this one's locator. Not hashed.
    #[serde(skip)]
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    Text,
    Skill(SkillPayload),
    Hook(HookPayload),
}

/// One cited span of an agents file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clause {
    /// Absolute path of the file.
    pub path: String,
    /// 1-based, inclusive.
    pub start_line: u32,
    pub end_line: u32,
    /// The span as written (a skill: its `SKILL.md`; a hook: a summary).
    pub text: String,
    /// Hex SHA-256 of the span (a skill: of its file manifest; a hook: of its
    /// canonical JSON).
    pub content_hash: String,
    pub kind: AgentsFileKind,
    /// The Space a Space-level clause belongs to.
    pub space_id: Option<String>,
    pub payload: Payload,
}

impl Clause {
    /// `path#Lstart-Lend`.
    pub fn citation(&self) -> String {
        format!("{}#L{}-L{}", self.path, self.start_line, self.end_line)
    }

    fn key(&self) -> (String, String) {
        (self.path.clone(), self.content_hash.clone())
    }

    pub fn target(&self) -> ImportTargetKind {
        self.kind.target().unwrap_or(ImportTargetKind::Unknown)
    }

    /// The stable locator a written row carries. A skill and a hook keep it
    /// across content edits, so a re-import finds the row it replaces.
    fn locator(&self) -> String {
        match &self.payload {
            Payload::Text => format!("agentsFile:{}", self.citation()),
            Payload::Skill(skill) => format!("agentsFile:{}", skill.dir.display()),
            Payload::Hook(hook) => {
                format!("{}{}:{}", hook_group_prefix(&self.path, hook), &text_hash(&hook.command)[..16], hook.index)
            }
        }
    }
}

/// `agentsFile:<path>#<event>:<matcher or *>:`, the part of a hook locator
/// shared by every command of one event and matcher in one file.
fn hook_group_prefix(path: &str, hook: &HookPayload) -> String {
    format!("agentsFile:{path}#{}:{}:", hook.event, hook.matcher.as_deref().unwrap_or("*"))
}

/// The T6 hook: the decision model's suggested directive kind for a clause,
/// from `hints` ([`crate::decision_suggestions`], filled only in `suggest`
/// mode). Only a directive placement of a directive clause is a kind the
/// worker can use: the target stays the deterministic mapping (D-104), and
/// any other placement is recorded on the proposal for the user instead.
/// No hint: the worker decides (`decision` when unsure).
pub fn classification_hint(clause: &Clause, hints: &ClassificationHints) -> Option<DirectiveKind> {
    match hints.get(&clause_subject(&clause.path, &clause.content_hash))? {
        Placement::Directive(kind) if clause.target() == ImportTargetKind::Directive => Some(*kind),
        _ => None,
    }
}

/// The clauses the decision model is asked to place: text clauses only (a
/// skill or a hook has one placement), at most the prompt's cap.
pub fn classification_inputs(fresh: &[Clause]) -> Vec<ClauseInput> {
    fresh
        .iter()
        .take(MAX_PROMPT_CLAUSES)
        .filter(|clause| matches!(clause.payload, Payload::Text))
        .map(|clause| ClauseInput {
            subject: clause_subject(&clause.path, &clause.content_hash),
            text: clause.text.clone(),
            file_kind: serde_json::to_value(clause.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
            target: clause.target().as_str().to_owned(),
        })
        .collect()
}

/// What one scan found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// Files (and skill folders) read.
    pub files: u32,
    pub clauses: Vec<Clause>,
    /// Sources found but not proposed, with why.
    pub skipped: Vec<SkippedSource>,
}

// ── discovery ───────────────────────────────────────────────────────────────

/// One source to read: its path (a skill's folder), kind and Space.
type Source = (PathBuf, AgentsFileKind, Option<String>);

/// Every agents file this device reads, deduplicated by path (the first
/// claim wins: user level, then Spaces by id), in a fixed order.
pub fn scan(home: &Path, spaces: &[ImportSpace]) -> Scan {
    mast_proto::env::assert_test_home_isolated(home);
    let (files, skipped) = discover(home, spaces);
    read_sources(files, skipped)
}

/// [`scan`] limited to the clauses cited at `paths` (clause paths: a skill
/// is cited at its `SKILL.md`): only those sources are read. A path that is
/// not one [`scan`] would read (relative, with `..`, outside every source
/// location, or claimed by an earlier source kind) has no clauses.
pub fn scan_paths(home: &Path, spaces: &[ImportSpace], paths: &BTreeSet<String>) -> Scan {
    mast_proto::env::assert_test_home_isolated(home);
    let mut spaces: Vec<&ImportSpace> = spaces.iter().collect();
    spaces.sort_by(|a, b| a.space_id.cmp(&b.space_id));
    let files = paths.iter().filter_map(|path| classify(home, &spaces, Path::new(path))).collect();
    read_sources(files, Vec::new())
}

/// The source `path` is in a full scan, found the way [`discover`] claims
/// it (same order, so the same kind and Space), without listing the rest.
fn classify(home: &Path, spaces: &[&ImportSpace], path: &Path) -> Option<Source> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let parent = path.parent()?;
    let entry_is_file = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    let markdown = entry_is_file && path.extension().is_some_and(|x| x == "md");
    // A skill is cited at its SKILL.md and read as its folder.
    let skill_in = |skills: &Path| {
        (name == "SKILL.md"
            && parent.parent() == Some(skills)
            && std::fs::symlink_metadata(parent).is_ok_and(|m| m.is_dir())
            && path.is_file())
        .then(|| parent.to_path_buf())
    };
    for (dir, file) in [(".claude", "CLAUDE.md"), (".codex", "AGENTS.md"), (".gemini", "GEMINI.md")] {
        if path == home.join(dir).join(file) && path.is_file() {
            return Some((path.to_path_buf(), AgentsFileKind::UserInstructions, None));
        }
    }
    if let Some(dir) = skill_in(&home.join(".claude").join("skills")) {
        return Some((dir, AgentsFileKind::Skill, None));
    }
    if path == home.join(".claude").join("settings.json") && path.is_file() {
        return Some((path.to_path_buf(), AgentsFileKind::Hook, None));
    }
    for space in spaces {
        let id = Some(space.space_id.clone());
        if matches!(name, "CLAUDE.md" | "AGENTS.md")
            && path.starts_with(&space.folder)
            && repo_instruction_files(&space.folder).iter().any(|p| p == path)
        {
            return Some((path.to_path_buf(), AgentsFileKind::RepoInstructions, id));
        }
        if markdown && parent == space.folder.join(".claude").join("rules") {
            return Some((path.to_path_buf(), AgentsFileKind::Rule, id));
        }
        if markdown && name != "MEMORY.md" && space.memory_roots.iter().any(|root| root == parent) {
            return Some((path.to_path_buf(), AgentsFileKind::MemoryNote, id));
        }
        if IMPORT_PROJECT_SKILLS_AND_HOOKS {
            if let Some(dir) = skill_in(&space.folder.join(".claude").join("skills")) {
                return Some((dir, AgentsFileKind::Skill, id));
            }
            if path == space.folder.join(".claude").join("settings.json") && path.is_file() {
                return Some((path.to_path_buf(), AgentsFileKind::Hook, id));
            }
        }
    }
    None
}

/// The sources a full scan reads, and the ones it leaves out with why.
fn discover(home: &Path, spaces: &[ImportSpace]) -> (Vec<Source>, Vec<SkippedSource>) {
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut files: Vec<Source> = Vec::new();
    let mut claim = |path: PathBuf, kind: AgentsFileKind, space: Option<&str>, files: &mut Vec<_>| {
        if seen.insert(path.clone()) {
            files.push((path, kind, space.map(str::to_owned)));
        }
    };
    for (dir, name) in [(".claude", "CLAUDE.md"), (".codex", "AGENTS.md"), (".gemini", "GEMINI.md")] {
        let path = home.join(dir).join(name);
        if path.is_file() {
            claim(path, AgentsFileKind::UserInstructions, None, &mut files);
        }
    }
    for dir in skill_dirs(&home.join(".claude").join("skills")) {
        claim(dir, AgentsFileKind::Skill, None, &mut files);
    }
    let user_settings = home.join(".claude").join("settings.json");
    if user_settings.is_file() {
        claim(user_settings, AgentsFileKind::Hook, None, &mut files);
    }
    let mut skipped: Vec<SkippedSource> = Vec::new();
    let mut spaces: Vec<&ImportSpace> = spaces.iter().collect();
    spaces.sort_by(|a, b| a.space_id.cmp(&b.space_id));
    for space in spaces {
        let seen_paths: BTreeSet<PathBuf> = files.iter().map(|(p, _, _)| p.clone()).collect();
        let id = Some(space.space_id.as_str());
        for path in repo_instruction_files(&space.folder) {
            claim(path, AgentsFileKind::RepoInstructions, id, &mut files);
        }
        for path in markdown_files(&space.folder.join(".claude").join("rules")) {
            claim(path, AgentsFileKind::Rule, id, &mut files);
        }
        for root in &space.memory_roots {
            for path in markdown_files(root) {
                if path.file_name().is_some_and(|n| n == "MEMORY.md") {
                    continue;
                }
                claim(path, AgentsFileKind::MemoryNote, id, &mut files);
            }
        }
        let project_skills = skill_dirs(&space.folder.join(".claude").join("skills"));
        let settings = space.folder.join(".claude").join("settings.json");
        if IMPORT_PROJECT_SKILLS_AND_HOOKS {
            for dir in project_skills {
                claim(dir, AgentsFileKind::Skill, id, &mut files);
            }
            if settings.is_file() {
                claim(settings, AgentsFileKind::Hook, id, &mut files);
            }
        } else {
            for dir in project_skills {
                skipped.push(SkippedSource { path: dir.join("SKILL.md").to_string_lossy().into_owned(), note: PROJECT_LEVEL_SKIPPED_NOTE.to_owned() });
            }
            let has_hooks = read_small(&settings).is_some_and(|text| !hook_clauses(&settings, &text, id).is_empty());
            if has_hooks && !seen_paths.contains(&settings) {
                skipped.push(SkippedSource { path: settings.to_string_lossy().into_owned(), note: PROJECT_LEVEL_SKIPPED_NOTE.to_owned() });
            }
        }
    }
    (files, skipped)
}

/// Read `files` into clauses (deduplicated, capped at [`MAX_CLAUSES`]).
fn read_sources(files: Vec<Source>, skipped: Vec<SkippedSource>) -> Scan {
    let mut scan = Scan { skipped, ..Default::default() };
    let mut keys = BTreeSet::new();
    'files: for (path, kind, space_id) in files {
        // A file too big or unreadable is listed as skipped, with why.
        let not_read = |shown: &Path, note: String, scan: &mut Scan| {
            scan.skipped.push(SkippedSource { path: shown.to_string_lossy().into_owned(), note });
        };
        let clauses = match kind {
            AgentsFileKind::Skill => match skill_clause(&path, space_id.as_deref()) {
                Ok(clause) => vec![clause],
                Err(note) => {
                    not_read(&path.join("SKILL.md"), note, &mut scan);
                    continue;
                }
            },
            AgentsFileKind::Hook => match read_source(&path) {
                Ok(text) => hook_clauses(&path, &text, space_id.as_deref()),
                Err(note) => {
                    not_read(&path, note, &mut scan);
                    continue;
                }
            },
            AgentsFileKind::MemoryNote => match read_source(&path) {
                Ok(text) if crate::directives::memory::read_marker(&text).is_none() => {
                    whole_file_clause(&path, &text, kind, space_id.as_deref()).into_iter().collect()
                }
                Ok(_) => continue,
                Err(note) => {
                    not_read(&path, note, &mut scan);
                    continue;
                }
            },
            _ => match read_source(&path) {
                Ok(text) => markdown_clauses(&path, &text, kind, space_id.as_deref()),
                Err(note) => {
                    not_read(&path, note, &mut scan);
                    continue;
                }
            },
        };
        scan.files += 1;
        for clause in clauses {
            if scan.clauses.len() >= MAX_CLAUSES {
                break 'files;
            }
            if keys.insert(clause.key()) {
                scan.clauses.push(clause);
            }
        }
    }
    scan.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    scan.skipped.dedup();
    scan
}

fn read_small(path: &Path) -> Option<String> {
    read_source(path).ok()
}

/// A source file's text, its size checked before it is read. `Err` is the
/// note the run summary shows for a file that is too big or unreadable.
fn read_source(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Not read: {e}"))?;
    if !meta.is_file() {
        return Err("Not read: not a file".to_owned());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("Not read: over the {} KiB file limit", MAX_FILE_BYTES / 1024));
    }
    std::fs::read_to_string(path).map_err(|e| format!("Not read: {e}"))
}

/// `CLAUDE.md` and `AGENTS.md` anywhere below a Space folder (git-ignored and
/// hidden directories skipped), and `.claude/CLAUDE.md`.
fn repo_instruction_files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if !folder.is_dir() {
        return found;
    }
    let walker = ignore::WalkBuilder::new(folder)
        .hidden(true)
        .follow_links(false)
        .max_depth(Some(MAX_WALK_DEPTH))
        .build();
    for entry in walker.flatten() {
        let is_file = entry.file_type().is_some_and(|t| t.is_file());
        let named = entry.file_name().to_str().is_some_and(|n| n == "CLAUDE.md" || n == "AGENTS.md");
        if is_file && named {
            found.push(entry.into_path());
        }
    }
    let dot = folder.join(".claude").join("CLAUDE.md");
    if dot.is_file() {
        found.push(dot);
    }
    found.sort();
    found.dedup();
    found
}

/// The `*.md` files directly in `dir`, sorted.
fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    paths.sort();
    paths
}

/// The skill folders (those with a `SKILL.md`) directly in `dir`, sorted.
fn skill_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .filter(|p| p.join("SKILL.md").is_file())
        .collect();
    dirs.sort();
    dirs
}

// ── clauses ─────────────────────────────────────────────────────────────────

fn clause_from_lines(
    path: &Path,
    lines: &[&str],
    (start, end): (usize, usize),
    kind: AgentsFileKind,
    space_id: Option<&str>,
) -> Clause {
    let text = lines[start..=end].join("\n");
    Clause {
        path: path.to_string_lossy().into_owned(),
        start_line: (start + 1) as u32,
        end_line: (end + 1) as u32,
        content_hash: text_hash(&text),
        text,
        kind,
        space_id: space_id.map(str::to_owned),
        payload: Payload::Text,
    }
}

/// One clause per top-level list item (with its continuation and nested
/// lines) or paragraph; headings, frontmatter, rules and comments are not
/// clauses, and a code fence stays with the clause it follows.
pub fn markdown_clauses(path: &Path, text: &str, kind: AgentsFileKind, space_id: Option<&str>) -> Vec<Clause> {
    let lines: Vec<&str> = text.lines().collect();
    markdown_spans(&lines)
        .into_iter()
        .map(|span| clause_from_lines(path, &lines, span, kind, space_id))
        .collect()
}

/// A memory note is one clause: its body, without the frontmatter.
fn whole_file_clause(path: &Path, text: &str, kind: AgentsFileKind, space_id: Option<&str>) -> Option<Clause> {
    let lines: Vec<&str> = text.lines().collect();
    let body = frontmatter_end(&lines);
    let first = body + lines[body..].iter().position(|l| !l.trim().is_empty())?;
    let last = lines.iter().rposition(|l| !l.trim().is_empty())?;
    Some(clause_from_lines(path, &lines, (first, last), kind, space_id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Paragraph,
    Item,
}

fn is_list_item(trimmed: &str) -> bool {
    if ["- ", "* ", "+ "].iter().any(|b| trimmed.starts_with(b)) || matches!(trimmed, "-" | "*" | "+") {
        return true;
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && {
        let rest = &trimmed[digits..];
        rest.starts_with(". ") || rest.starts_with(") ")
    }
}

fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes) && trimmed[hashes..].chars().next().is_none_or(char::is_whitespace)
}

fn is_thematic_break(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && ['-', '*', '_', '='].iter().any(|m| compact.chars().all(|c| c == *m))
}

fn fence_marker(trimmed: &str) -> Option<&'static str> {
    if trimmed.starts_with("```") {
        Some("```")
    } else if trimmed.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

/// The index of the first line after a leading `---` frontmatter block (0
/// when there is none).
fn frontmatter_end(lines: &[&str]) -> usize {
    if lines.first().map(|l| l.trim_end()) == Some("---")
        && let Some(end) = lines.iter().skip(1).position(|l| matches!(l.trim_end(), "---" | "..."))
    {
        end + 2
    } else {
        0
    }
}

/// Whether `trimmed` (a line with under four spaces of indent) is a setext
/// heading underline: only `=` or only `-`.
fn is_setext_underline(trimmed: &str) -> bool {
    let underline = trimmed.trim_end();
    !underline.is_empty() && (underline.chars().all(|c| c == '=') || underline.chars().all(|c| c == '-'))
}

/// 0-based inclusive line spans of the clauses of a markdown file.
fn markdown_spans(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut i = frontmatter_end(lines);
    let mut spans = Vec::new();
    let mut open: Option<(usize, usize, Block)> = None;
    let mut fence: Option<&'static str> = None;
    let mut comment = false;
    let mut blank = false;
    let close = |open: &mut Option<(usize, usize, Block)>, spans: &mut Vec<(usize, usize)>| {
        if let Some((start, end, _)) = open.take() {
            spans.push((start, end));
        }
    };
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        i += 1;
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            if let Some(block) = open.as_mut() {
                block.1 = i - 1;
            }
            continue;
        }
        if comment {
            comment = !trimmed.contains("-->");
            continue;
        }
        if trimmed.is_empty() {
            blank = true;
            continue;
        }
        if trimmed.starts_with("<!--") {
            comment = !trimmed.contains("-->");
            continue;
        }
        // A setext underline right under a paragraph makes the whole
        // paragraph a heading, so it is not a clause.
        if indent < 4 && !blank && matches!(open, Some((_, _, Block::Paragraph))) && is_setext_underline(trimmed) {
            open = None;
            continue;
        }
        if indent < 4 && (is_heading(trimmed) || is_thematic_break(trimmed)) {
            close(&mut open, &mut spans);
            blank = false;
            continue;
        }
        let item = indent == 0 && is_list_item(trimmed);
        let marker = fence_marker(trimmed);
        let continues = match open {
            None => false,
            Some(_) if item => false,
            // A fence right after a clause (blank lines between) belongs to it.
            Some(_) if marker.is_some() => true,
            Some((_, _, Block::Item)) => indent > 0 || !blank,
            Some((_, _, Block::Paragraph)) => !blank,
        };
        if continues {
            if let Some(block) = open.as_mut() {
                block.1 = i - 1;
            }
        } else {
            // A one-line lead-in ("Rules:") of a list is not a clause.
            let lead_in = item
                && matches!(open, Some((s, e, Block::Paragraph)) if s == e && lines[e].trim_end().ends_with(':'));
            if lead_in {
                open = None;
            }
            close(&mut open, &mut spans);
            open = Some((i - 1, i - 1, if item { Block::Item } else { Block::Paragraph }));
        }
        if let Some(marker) = marker {
            fence = Some(marker);
        }
        blank = false;
    }
    close(&mut open, &mut spans);
    spans
}

fn frontmatter_field(text: &str, field: &str) -> Option<String> {
    let rest = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n"))?;
    let (front, _) = rest.split_once("\n---")?;
    front.lines().find_map(|line| {
        let value = line.strip_prefix(field)?.strip_prefix(':')?;
        let value = value.trim().trim_matches('"').trim_matches('\'').trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// A skill folder as one clause cited at its whole `SKILL.md`, hashed over its
/// file manifest (so an edit to any file is a new hash).
fn skill_clause(dir: &Path, space_id: Option<&str>) -> Result<Clause, String> {
    let skill_md = dir.join("SKILL.md");
    let manifest_text = read_source(&skill_md)?;
    let mut files = Vec::new();
    let mut problem = None;
    let mut stack = vec![dir.to_path_buf()];
    let mut total = 0usize;
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') || kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .map(|p| p.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"))
                .unwrap_or_default();
            // The size is checked before the file is read.
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if size > MAX_SKILL_FILE_BYTES as u64 {
                total = total.saturating_add(usize::try_from(size).unwrap_or(usize::MAX));
                problem.get_or_insert(format!("{relative} is over the 128 KiB file limit"));
                continue;
            }
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    problem.get_or_insert(format!("{relative} could not be read: {error}"));
                    continue;
                }
            };
            total += bytes.len();
            let content = match String::from_utf8(bytes) {
                Ok(content) => content,
                Err(_) => {
                    problem.get_or_insert(format!("{relative} is not UTF-8 text"));
                    continue;
                }
            };
            files.push((relative, content, executable(&path)));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    if files.len() > MAX_SKILL_FILES {
        problem.get_or_insert(format!("{} files, over the {MAX_SKILL_FILES} file limit", files.len()));
    }
    if total > MAX_SKILL_BYTES {
        problem.get_or_insert("over the 1 MiB skill limit".to_owned());
    }
    let manifest: String = files
        .iter()
        .map(|(path, content, exec)| format!("{path}\0{}\0{}\n", text_hash(content), u8::from(*exec)))
        .collect();
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lines = manifest_text.lines().count().max(1) as u32;
    let name = frontmatter_field(&manifest_text, "name").unwrap_or(dir_name);
    if !mast_proto::user_config::valid_skill_name(&name) {
        problem.get_or_insert(mast_proto::user_config::invalid_skill_name_message(&name));
    }
    Ok(Clause {
        path: skill_md.to_string_lossy().into_owned(),
        start_line: 1,
        end_line: lines,
        text: manifest_text.clone(),
        content_hash: text_hash(&manifest),
        kind: AgentsFileKind::Skill,
        space_id: space_id.map(str::to_owned),
        payload: Payload::Skill(SkillPayload {
            dir: dir.to_path_buf(),
            name,
            description: frontmatter_field(&manifest_text, "description").unwrap_or_default(),
            files,
            problem,
        }),
    })
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(_path: &Path) -> bool {
    false
}

/// `PreToolUse` → `preToolUse`.
fn neutral_event(event: &str) -> String {
    let mut chars = event.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// One clause per command hook in a `settings.json`, cited at the line of its
/// command.
pub fn hook_clauses(path: &Path, text: &str, space_id: Option<&str>) -> Vec<Clause> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else { return Vec::new() };
    let Some(events) = value.get("hooks").and_then(|h| h.as_object()) else { return Vec::new() };
    let lines: Vec<&str> = text.lines().collect();
    let mut clauses = Vec::new();
    let mut seen: HashMap<(String, Option<String>, String), usize> = HashMap::new();
    let mut used_lines = std::collections::HashSet::new();
    for (event, groups) in events {
        for group in groups.as_array().into_iter().flatten() {
            let matcher = group.get("matcher").and_then(|m| m.as_str()).filter(|m| !m.is_empty() && *m != "*");
            for hook in group.get("hooks").and_then(|h| h.as_array()).into_iter().flatten() {
                if hook.get("type").and_then(|t| t.as_str()).is_some_and(|t| t != "command") {
                    continue;
                }
                let Some(command) = hook.get("command").and_then(|c| c.as_str()).filter(|c| !c.trim().is_empty())
                else {
                    continue;
                };
                let timeout_secs =
                    hook.get("timeout").and_then(|t| t.as_u64()).and_then(|t| u32::try_from(t).ok());
                let slot = seen.entry((event.clone(), matcher.map(str::to_owned), command.to_owned())).or_default();
                let index = *slot;
                *slot += 1;
                let payload = HookPayload {
                    event: neutral_event(event),
                    matcher: matcher.map(str::to_owned),
                    command: command.to_owned(),
                    timeout_secs,
                    index,
                };
                let escaped = serde_json::to_string(command).unwrap_or_default();
                let needle = escaped.trim_matches('"');
                let line = command_line(&lines, event, needle, &mut used_lines);
                let canonical = serde_json::to_string(&payload).unwrap_or_default();
                clauses.push(Clause {
                    path: path.to_string_lossy().into_owned(),
                    start_line: line,
                    end_line: line,
                    text: format!(
                        "{} hook{}: {command}",
                        payload.event,
                        matcher.map(|m| format!(" on {m}")).unwrap_or_default()
                    ),
                    content_hash: text_hash(&canonical),
                    kind: AgentsFileKind::Hook,
                    space_id: space_id.map(str::to_owned),
                    payload: Payload::Hook(payload),
                });
            }
        }
    }
    clauses
}

/// The 1-based line of a hook command: the first line not already cited that
/// holds it, searching from the line of its event's key so each of several
/// identical commands cites its own line; else line 1.
fn command_line(lines: &[&str], event: &str, needle: &str, used: &mut std::collections::HashSet<usize>) -> u32 {
    let key = format!("{event:?}");
    let from = lines.iter().position(|l| l.contains(&key)).unwrap_or(0);
    let unused = |n: &usize| !used.contains(n) && lines[*n].contains(needle);
    let found = (from..lines.len()).find(unused).or_else(|| (0..lines.len()).find(unused));
    match found {
        Some(n) => {
            used.insert(n);
            n as u32 + 1
        }
        None => lines.iter().position(|l| l.contains(needle)).map_or(1, |n| n as u32 + 1),
    }
}

// ── ledger ──────────────────────────────────────────────────────────────────

/// The row a proposal wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Written {
    /// A `workItemInstructionProposals` row.
    #[serde(rename_all = "camelCase")]
    Instruction { space_id: String, proposal_id: String },
    /// A proposed directive.
    #[serde(rename_all = "camelCase")]
    Directive { space_id: String, directive_id: String },
    /// A skill or hook proposal, kept only here until reviewed.
    #[serde(rename_all = "camelCase")]
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<Decision>,
    },
    /// Written by a later version: kept as it is, never re-proposed.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum Decision {
    #[serde(rename_all = "camelCase")]
    Approved { at_ms: i64, row_id: String },
    #[serde(rename_all = "camelCase")]
    Rejected { at_ms: i64 },
    /// Written by a later version.
    #[serde(other)]
    Unknown,
}

/// One proposal the import made: its citation and the copy of what it
/// proposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpanRecord {
    pub id: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content_hash: String,
    pub file_kind: AgentsFileKind,
    pub target: ImportTargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_budget: Option<String>,
    pub written: Written,
    pub created_at_ms: i64,
    /// The decision model's placement (T6, `suggest` mode): a suggestion
    /// shown with the proposal, never applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_placement: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRecord {
    pub chat_id: String,
    pub space_id: String,
    pub started_at_ms: i64,
    /// The run's work item, completed once every clause it was given is
    /// proposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// The run's nonce (its clauses and attempt): a retry of the same click
    /// finds this record and reuses its item and chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_nonce: Option<String>,
    /// `(path, contentHash)` of each clause the run was given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clauses: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ledger {
    #[serde(default)]
    pub workers: Vec<WorkerRecord>,
    #[serde(default)]
    pub spans: Vec<SpanRecord>,
}

impl Ledger {
    fn find(&self, path: &str, hash: &str) -> Option<&SpanRecord> {
        self.spans.iter().find(|s| s.path == path && s.content_hash == hash)
    }
}

/// The record id of a span.
pub fn span_id(path: &str, hash: &str) -> String {
    format!("agents-import:{}", &text_hash(&format!("{path}\n{hash}"))[..40])
}

/// The operation id of a span's write: one per `(path, hash, target)`, so a
/// retry lands on the same row.
fn write_operation_id(path: &str, hash: &str, target: ImportTargetKind) -> String {
    format!("agents-import:{}", &text_hash(&format!("{path}\n{hash}\n{}", target.as_str()))[..40])
}

// ── the service ─────────────────────────────────────────────────────────────

/// What `import_propose` asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposeArgs {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content_hash: String,
    pub target: String,
    #[serde(default)]
    pub directive_kind: Option<String>,
    pub text: String,
}

/// What `import_propose` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposeOutcome {
    /// `proposed`, or `alreadyProposed` when the span was proposed before
    /// (nothing written).
    pub status: &'static str,
    pub proposal_id: String,
    pub target: ImportTargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub over_budget: Option<String>,
    /// Clauses this worker was given that are not resolved yet (neither
    /// proposed nor gone from their file). At 0 the run's work item is
    /// completed: the worker replies and stops.
    pub remaining: u32,
}

/// A started (or found again) import run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedRun {
    pub work_item_id: String,
    pub chat_id: String,
    /// The `create_chat` operation id: launching twice is one chat.
    pub chat_operation_id: String,
    /// `true` when the device's live run was found again.
    pub existing: bool,
    /// The clauses the run was given.
    pub clauses: u32,
    /// New clauses the run does not cover (past the per-run cap, or found
    /// after a live run started): the next run proposes them.
    pub queued: u32,
}

/// The import's state on this device: the ledger file, guarded by one lock.
pub struct AgentsImport {
    data_dir: PathBuf,
    home: PathBuf,
    lock: Mutex<()>,
    /// The registered workers' chat ids, read once (the catalog asks on
    /// every tool call).
    workers: Mutex<Option<BTreeSet<String>>>,
    /// The modified time and length of a ledger that did not parse, so
    /// `is_worker` does not read (and back up) it again until it changes.
    broken_ledger: Mutex<Option<LedgerStamp>>,
}

type LedgerStamp = (Option<std::time::SystemTime>, u64);

/// What a start found: the clauses to hand the worker and the rest.
#[derive(Debug, Default)]
pub struct Prepared {
    pub files: u32,
    pub fresh: Vec<Clause>,
    pub already_proposed: u32,
    pub source_changed: Vec<AgentsImportProposalView>,
    /// Sources left out pending a decision (project-level skills and hooks).
    pub skipped: Vec<SkippedSource>,
}

impl AgentsImport {
    pub fn new(data_dir: PathBuf, home: PathBuf) -> Self {
        Self { data_dir, home, lock: Mutex::new(()), workers: Mutex::new(None), broken_ledger: Mutex::new(None) }
    }

    fn ledger_path(&self) -> PathBuf {
        self.data_dir.join(LEDGER_FILE)
    }

    /// The ledger. A missing file is an empty ledger. A file that does not
    /// parse is backed up beside itself (`agents-import.json.<ms>.bak`, once
    /// per distinct content) and refused, so nothing overwrites the span
    /// history (rejected spans stay rejected, D-93).
    pub fn load(&self) -> Result<Ledger, String> {
        let path = self.ledger_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Ledger::default()),
            Err(e) => return Err(format!("agents import ledger: {e}")),
        };
        match serde_json::from_slice(&bytes) {
            Ok(ledger) => Ok(ledger),
            Err(error) => {
                let backup = self.back_up(&bytes);
                Err(format!(
                    "The agents import ledger {} does not parse ({error}); it is kept as it is{}. Fix or remove it, \
                     then run Import Agents Files again",
                    path.display(),
                    match backup {
                        Ok(b) => format!(" and backed up to {}", b.display()),
                        Err(e) => format!(" (backup failed: {e})"),
                    }
                ))
            }
        }
    }

    /// Copy unreadable ledger bytes to a timestamped `.bak`, unless a backup
    /// with the same bytes already exists.
    fn back_up(&self, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let prefix = format!("{LEDGER_FILE}.");
        if let Ok(entries) = std::fs::read_dir(&self.data_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // The length is compared before a backup is read.
                if name.starts_with(&prefix)
                    && name.ends_with(".bak")
                    && entry.metadata().is_ok_and(|m| m.len() == bytes.len() as u64)
                    && std::fs::read(entry.path()).is_ok_and(|b| b == bytes)
                {
                    return Ok(entry.path());
                }
            }
        }
        let path = self.data_dir.join(format!("{prefix}{}.bak", chrono::Utc::now().timestamp_millis()));
        std::fs::write(&path, bytes)?;
        Ok(path)
    }

    fn save(&self, ledger: &Ledger) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(ledger).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&self.data_dir).map_err(|e| format!("agents import ledger: {e}"))?;
        crate::local_import::write_atomically(&self.ledger_path(), &bytes)
            .map_err(|e| format!("agents import ledger: {e}"))
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `chat_id` is an import worker started on this device.
    pub fn is_worker(&self, chat_id: &str) -> bool {
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if workers.is_none() {
            // An unreadable ledger answers no, and is read again only once
            // it changes (the catalog asks on every tool call).
            let stamp: Option<LedgerStamp> =
                std::fs::metadata(self.ledger_path()).ok().map(|m| (m.modified().ok(), m.len()));
            let mut broken = self.broken_ledger.lock().unwrap_or_else(|e| e.into_inner());
            if stamp.is_some() && *broken == stamp {
                return false;
            }
            let Ok(ledger) = self.load() else {
                *broken = stamp;
                return false;
            };
            *broken = None;
            *workers = Some(ledger.workers.into_iter().map(|w| w.chat_id).collect());
        }
        workers.as_ref().is_some_and(|w| w.contains(chat_id))
    }

    fn remember_worker(&self, chat_id: &str) {
        if let Some(workers) = self.workers.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            workers.insert(chat_id.to_owned());
        }
    }

    /// Start (or find again) one import run in `space_id`: its work item and
    /// its worker's chat id, registered so the chat's first tool list is
    /// already its one-tool catalog. The chat itself is launched by the
    /// caller with [`StartedRun::chat_operation_id`].
    ///
    /// The run's nonce is this device, Space and the clauses it hands out,
    /// plus how many earlier runs of the same clauses finished.
    ///
    /// One run per device: while a run is live (its item neither completed
    /// nor archived, in whichever Space it was started), every start returns
    /// that run, whatever it has proposed since and whichever Space was
    /// chosen: a double click, a resent request or a second click mid-run
    /// gets the same item and chat back, and nothing is created twice. A run
    /// whose chat ended (`chat_ended(chat_id, started_at_ms)`) is closed and
    /// a new one starts.
    #[allow(clippy::too_many_arguments)]
    pub fn start_run(
        &self,
        service: &WorkOutlineService,
        device_id: &str,
        space_id: &str,
        fresh: &[Clause],
        skipped: &[SkippedSource],
        now_ms: i64,
        chat_ended: impl Fn(&str, i64) -> bool,
    ) -> Result<StartedRun, String> {
        let _guard = self.guard();
        let mut ledger = self.load()?;
        let assigned = &fresh[..fresh.len().min(MAX_PROMPT_CLAUSES)];
        let mut keys: Vec<(String, String)> =
            assigned.iter().map(|c| (c.path.clone(), c.content_hash.clone())).collect();
        keys.sort();
        let base = &text_hash(&format!(
            "{device_id}\n{space_id}\n{}",
            keys.iter().map(|(p, h)| format!("{p}\t{h}")).collect::<Vec<_>>().join("\n")
        ))[..32];
        // The run's item lives in the Space the run was started in.
        let live = |w: &WorkerRecord| {
            w.work_item_id.as_deref().is_some_and(|item_id| {
                service
                    .snapshot(&w.space_id)
                    .items
                    .iter()
                    .any(|i| i.id == item_id && i.archived_at.is_none() && i.status != WorkItemStatus::Completed)
            })
        };
        let same_run = |w: &&WorkerRecord| w.run_nonce.as_deref().is_some_and(|n| n.starts_with(&format!("{base}.")));
        let live_run =
            ledger.workers.iter().find(|w| w.run_nonce.is_some() && w.completed_at_ms.is_none() && live(w));
        // A run whose chat finished, failed or was archived with clauses
        // left is dead: close it and launch afresh instead of returning it.
        if let Some(run) = live_run.filter(|w| chat_ended(&w.chat_id, w.started_at_ms)) {
            let (chat_id, work_item_id) = (run.chat_id.clone(), run.work_item_id.clone().unwrap_or_default());
            self.close_run(service, &mut ledger, &chat_id, &work_item_id, now_ms)?;
        } else if let Some(run) = live_run {
            let covered: BTreeSet<(&str, &str)> = run.clauses.iter().map(|(p, h)| (p.as_str(), h.as_str())).collect();
            let queued = fresh.iter().filter(|c| !covered.contains(&(c.path.as_str(), c.content_hash.as_str()))).count();
            return Ok(StartedRun {
                work_item_id: run.work_item_id.clone().unwrap_or_default(),
                chat_id: run.chat_id.clone(),
                chat_operation_id: format!("agents-import-chat:{}", run.run_nonce.as_deref().unwrap_or_default()),
                existing: true,
                clauses: run.clauses.len() as u32,
                queued: queued as u32,
            });
        }
        let attempt = ledger.workers.iter().filter(same_run).count();
        let nonce = format!("{base}.{attempt}");
        let mut description = format!(
            "Propose this device's agents files as instructions, directives, skills and hooks ({} clauses). \
             Nothing is applied until you approve it.",
            assigned.len()
        );
        describe_skipped(&mut description, skipped);
        let item_operation = format!("agents-import-item:{nonce}");
        let item = WorkOutlineMutation::CreateWorkItem(mast_proto::CreateWorkItemParams {
            space_id: space_id.to_owned(),
            parent_work_item_id: None,
            placement: Default::default(),
            title: WORK_ITEM_TITLE.to_owned(),
            description: Some(description),
            status: None,
            operation_id: item_operation.clone(),
        });
        let work_item_id = match service.mutate(&item) {
            Ok(reply) => reply.work_item_id.unwrap_or_else(|| derive_id(&item_operation, mast_proto::roles::ITEM)),
            Err(e) if e.code == WorkOutlineErrorCode::OperationConflict => {
                derive_id(&item_operation, mast_proto::roles::ITEM)
            }
            Err(e) => return Err(e.to_wire_message()),
        };
        let chat_operation_id = format!("agents-import-chat:{nonce}");
        let chat_id = derive_id(&chat_operation_id, mast_proto::roles::CHAT);
        ledger.workers.retain(|w| w.chat_id != chat_id);
        ledger.workers.push(WorkerRecord {
            chat_id: chat_id.clone(),
            space_id: space_id.to_owned(),
            started_at_ms: now_ms,
            work_item_id: Some(work_item_id.clone()),
            run_nonce: Some(nonce),
            clauses: keys,
            completed_at_ms: None,
        });
        self.save(&ledger)?;
        self.remember_worker(&chat_id);
        Ok(StartedRun {
            work_item_id,
            chat_id,
            chat_operation_id,
            existing: false,
            clauses: assigned.len() as u32,
            queued: (fresh.len() - assigned.len()) as u32,
        })
    }

    /// The run's chat did not launch: close the run (its item archived, its
    /// record finished) so the next click starts a fresh run with a fresh
    /// chat instead of returning this one.
    pub fn abandon_run(&self, service: &WorkOutlineService, run: &StartedRun, now_ms: i64) -> Result<(), String> {
        let _guard = self.guard();
        let mut ledger = self.load()?;
        self.close_run(service, &mut ledger, &run.chat_id, &run.work_item_id, now_ms)
    }

    /// Finish a run that will not complete (saved), and archive its item.
    fn close_run(
        &self,
        service: &WorkOutlineService,
        ledger: &mut Ledger,
        chat_id: &str,
        work_item_id: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        let Some(record) = ledger.workers.iter_mut().find(|w| w.chat_id == chat_id) else { return Ok(()) };
        record.completed_at_ms = Some(now_ms);
        self.save(ledger)?;
        let archive = WorkOutlineMutation::ArchiveWorkItem(mast_proto::ArchiveWorkItemParams {
            work_item_id: work_item_id.to_owned(),
            descendant_archive_policy: mast_proto::DescendantArchivePolicy::ArchiveDescendants,
            operation_id: format!("agents-import-abandon:{chat_id}"),
        });
        service.mutate(&archive).map(|_| ()).map_err(|e| e.to_wire_message())
    }

    /// Complete the worker's run once every clause it was given is resolved:
    /// proposed, or no longer in its file ("source changed": the edited text
    /// is a new clause for the next run). Its work item is marked completed
    /// (so the item and its chat finish). `current` gives the `(path, hash)`
    /// set of the clauses now in the given files (the distinct paths of the
    /// unproposed clauses), and is called only when some are unproposed.
    /// Returns how many of its clauses are still unresolved.
    fn finish_run(
        &self,
        service: &WorkOutlineService,
        ledger: &mut Ledger,
        chat_id: &str,
        now_ms: i64,
        current: impl FnOnce(&BTreeSet<String>) -> BTreeSet<(String, String)>,
    ) -> u32 {
        let Some(index) = ledger.workers.iter().position(|w| w.chat_id == chat_id) else { return 0 };
        let worker = &ledger.workers[index];
        let unproposed: Vec<&(String, String)> =
            worker.clauses.iter().filter(|(p, h)| ledger.find(p, h).is_none()).collect();
        let remaining = if unproposed.is_empty() {
            0
        } else {
            let paths: BTreeSet<String> = unproposed.iter().map(|(p, _)| p.clone()).collect();
            let current = current(&paths);
            unproposed.iter().filter(|key| current.contains(**key)).count() as u32
        };
        if remaining > 0 || worker.completed_at_ms.is_some() {
            return remaining;
        }
        let Some(item_id) = worker.work_item_id.clone() else { return 0 };
        let complete = WorkOutlineMutation::UpdateWorkItem(mast_proto::UpdateWorkItemParams {
            work_item_id: item_id.clone(),
            changes: mast_proto::WorkItemChanges { status: Some(WorkItemStatus::Completed), ..Default::default() },
            operation_id: format!("agents-import-done:{}", worker.run_nonce.as_deref().unwrap_or(chat_id)),
        });
        match service.mutate_as(&complete, &service.system_actor()) {
            Ok(_) => ledger.workers[index].completed_at_ms = Some(now_ms),
            Err(error) => tracing::warn!(%error, item_id, "agents import: the run's item was not completed"),
        }
        0
    }

    /// The Spaces hosted on this device, each with its memory roots.
    pub fn spaces(&self, workspace: &WorkspaceHost) -> Vec<ImportSpace> {
        let device = workspace.device_id().to_owned();
        workspace
            .read_spaces()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.device_id == device && !s.path.is_empty())
            .map(|space| {
                let roots =
                    crate::directives::retire::space_memory_roots(&device, &space, &self.data_dir, &self.home);
                ImportSpace {
                    space_id: space.id.clone(),
                    folder: PathBuf::from(&space.path),
                    memory_roots: roots.roots().to_vec(),
                }
            })
            .collect()
    }

    pub fn scan(&self, workspace: &WorkspaceHost) -> Scan {
        scan(&self.home, &self.spaces(workspace))
    }

    /// Scan, and split the clauses into new ones (for the worker) and ones
    /// already proposed. Writes nothing.
    pub fn prepare(
        &self,
        service: &WorkOutlineService,
        workspace: &WorkspaceHost,
        now_ms: i64,
    ) -> Result<Prepared, String> {
        let scan = self.scan(workspace);
        let ledger = self.load()?;
        let mut prepared = Prepared { files: scan.files, skipped: scan.skipped.clone(), ..Default::default() };
        for clause in &scan.clauses {
            if ledger.find(&clause.path, &clause.content_hash).is_some() {
                prepared.already_proposed += 1;
            } else {
                prepared.fresh.push(clause.clone());
            }
        }
        prepared.source_changed = self
            .views(service, workspace, &ledger, &scan, now_ms)
            .into_iter()
            .filter(|v| v.source_changed)
            .collect();
        Ok(prepared)
    }

    /// Every proposal the import made, with its current state.
    pub fn list(
        &self,
        service: &WorkOutlineService,
        workspace: &WorkspaceHost,
        now_ms: i64,
    ) -> Result<Vec<AgentsImportProposalView>, String> {
        let ledger = self.load()?;
        let scan = self.scan(workspace);
        Ok(self.views(service, workspace, &ledger, &scan, now_ms))
    }

    fn views(
        &self,
        service: &WorkOutlineService,
        workspace: &WorkspaceHost,
        ledger: &Ledger,
        scan: &Scan,
        now_ms: i64,
    ) -> Vec<AgentsImportProposalView> {
        let mut proposals: HashMap<String, InstructionProposalStatus> = HashMap::new();
        let mut directives: HashMap<String, DirectiveView> = HashMap::new();
        let spaces: BTreeSet<&str> = ledger
            .spans
            .iter()
            .filter_map(|s| match &s.written {
                Written::Instruction { space_id, .. } | Written::Directive { space_id, .. } => Some(space_id.as_str()),
                Written::Local { .. } | Written::Unknown => None,
            })
            .collect();
        for space in spaces {
            for p in service.snapshot(space).instruction_proposals {
                proposals.insert(p.id, p.status);
            }
            for v in workspace.directive_views(space, now_ms) {
                directives.insert(v.id.clone(), v);
            }
        }
        let current: BTreeSet<(&str, &str)> =
            scan.clauses.iter().map(|c| (c.path.as_str(), c.content_hash.as_str())).collect();
        ledger
            .spans
            .iter()
            .map(|span| {
                let (state, written_id) = match &span.written {
                    Written::Instruction { proposal_id, .. } => (
                        match proposals.get(proposal_id) {
                            Some(InstructionProposalStatus::Approved) => ImportProposalState::Approved,
                            Some(InstructionProposalStatus::Rejected) => ImportProposalState::Rejected,
                            _ => ImportProposalState::Pending,
                        },
                        Some(proposal_id.clone()),
                    ),
                    Written::Directive { directive_id, .. } => {
                        (directive_state(directives.get(directive_id)), Some(directive_id.clone()))
                    }
                    Written::Local { decision } => match decision {
                        None => (ImportProposalState::Pending, None),
                        Some(Decision::Approved { row_id, .. }) => (ImportProposalState::Approved, Some(row_id.clone())),
                        Some(Decision::Rejected { .. }) => (ImportProposalState::Rejected, None),
                        Some(Decision::Unknown) => (ImportProposalState::Pending, None),
                    },
                    Written::Unknown => (ImportProposalState::Pending, None),
                };
                let source_changed = state == ImportProposalState::Approved
                    && !current.contains(&(span.path.as_str(), span.content_hash.as_str()));
                AgentsImportProposalView {
                    id: span.id.clone(),
                    path: span.path.clone(),
                    start_line: span.start_line,
                    end_line: span.end_line,
                    content_hash: span.content_hash.clone(),
                    file_kind: span.file_kind,
                    target: span.target,
                    directive_kind: span.directive_kind.clone(),
                    space_id: span.space_id.clone(),
                    text: span.text.clone(),
                    state,
                    over_budget: span.over_budget.clone(),
                    source_changed,
                    written_id,
                    suggested_placement: span.suggested_placement.clone(),
                }
            })
            .collect()
    }

    /// `import_propose`: write one clause's proposal (as the system actor, so
    /// it stays proposed) and record it. Only a registered worker may call it.
    pub fn propose(
        &self,
        service: &WorkOutlineService,
        workspace: &WorkspaceHost,
        chat_id: &str,
        args: &ProposeArgs,
        now_ms: i64,
    ) -> Result<ProposeOutcome, String> {
        let _guard = self.guard();
        let mut ledger = self.load()?;
        let worker = ledger
            .workers
            .iter()
            .find(|w| w.chat_id == chat_id)
            .cloned()
            .ok_or("Only the Import Agents Files worker may call import_propose")?;
        if let Some(record) = ledger.find(&args.path, &args.content_hash) {
            let mut outcome = ProposeOutcome {
                status: "alreadyProposed",
                proposal_id: record.id.clone(),
                target: record.target,
                written_id: None,
                over_budget: record.over_budget.clone(),
                remaining: 0,
            };
            let before = ledger.clone();
            outcome.remaining = self.finish_run(service, &mut ledger, chat_id, now_ms, |paths| {
                current_keys(&scan_paths(&self.home, &self.spaces(workspace), paths))
            });
            if ledger != before {
                self.save(&ledger)?;
            }
            return Ok(outcome);
        }
        // Only the cited file is read (and, to complete the run, the files
        // of its other unproposed clauses).
        let spaces = self.spaces(workspace);
        let rescan = |paths: &BTreeSet<String>| current_keys(&scan_paths(&self.home, &spaces, paths));
        let scan = scan_paths(&self.home, &spaces, &BTreeSet::from([args.path.clone()]));
        let Some(clause) = scan.clauses.iter().find(|c| c.path == args.path && c.content_hash == args.content_hash)
        else {
            // The file changed mid-run: this clause is resolved ("source
            // changed"), so the run can still complete.
            let before = ledger.clone();
            self.finish_run(service, &mut ledger, chat_id, now_ms, rescan);
            if ledger != before {
                self.save(&ledger)?;
            }
            return Err(
                "No clause of that file has that contentHash now: the file changed (skip it; the next run \
                 proposes the new text) or the citation is wrong"
                    .to_owned(),
            );
        };
        if (clause.start_line, clause.end_line) != (args.start_line, args.end_line) {
            return Err(format!(
                "The clause with that contentHash is at lines {}-{}, not {}-{}",
                clause.start_line, clause.end_line, args.start_line, args.end_line
            ));
        }
        let target = clause.target();
        if ImportTargetKind::parse(&args.target) != Some(target) {
            return Err(format!("A {:?} clause can only be proposed as target {:?}", clause.kind, target.as_str()));
        }
        let text = args.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() && matches!(clause.payload, Payload::Text) {
            return Err("The proposed text is empty".to_owned());
        }
        let directive_kind = match target {
            ImportTargetKind::Directive => Some(parse_directive_kind(args.directive_kind.as_deref())?),
            _ => None,
        };
        let operation_id = write_operation_id(&clause.path, &clause.content_hash, target);
        let (text, over_budget) = self.fit(service, workspace, clause, &worker, text, &operation_id, now_ms);
        let written = match target {
            ImportTargetKind::MastGlobal | ImportTargetKind::SpaceInstruction => {
                let (space_id, scope) = match target {
                    ImportTargetKind::MastGlobal => (worker.space_id.clone(), InstructionProposalTarget::mast_global()),
                    _ => (
                        clause.space_id.clone().unwrap_or_else(|| worker.space_id.clone()),
                        InstructionProposalTarget::space_root(),
                    ),
                };
                let mutation = WorkOutlineMutation::ProposeWorkItemInstruction(ProposeWorkItemInstructionParams {
                    space_id: Some(space_id.clone()),
                    target: scope,
                    origin: InstructionProposalOrigin { chat_id: Some(chat_id.to_owned()), ..Default::default() },
                    text: text.clone(),
                    action: ProposalAction::Add,
                    instruction_id: None,
                    rationale: Some(format!("Imported from {}", clause.citation())),
                    supersedes_proposal_id: None,
                    operation_id: operation_id.clone(),
                });
                let proposal_id = match service.mutate_as(&mutation, &service.system_actor()) {
                    Ok(reply) => reply.proposal_id.unwrap_or_else(|| derive_id(&operation_id, mast_proto::roles::PROPOSAL)),
                    Err(e) if e.code == WorkOutlineErrorCode::OperationConflict => {
                        derive_id(&operation_id, mast_proto::roles::PROPOSAL)
                    }
                    Err(e) => return Err(e.to_wire_message()),
                };
                Written::Instruction { space_id, proposal_id }
            }
            ImportTargetKind::Directive => {
                let space_id = clause.space_id.clone().unwrap_or_else(|| worker.space_id.clone());
                let mutation = WorkOutlineMutation::ProposeDirective(Box::new(ProposeDirectiveParams {
                    space_id: Some(space_id.clone()),
                    scope: DirectiveScope::space_root(),
                    kind: directive_kind.unwrap_or_default(),
                    topic: String::new(),
                    text: text.clone(),
                    source: Some(DirectiveSource::Import { locator: clause.locator() }),
                    supersedes: Vec::new(),
                    expires_when: None,
                    rationale: Some(format!("Imported from {}", clause.citation())),
                    overrides: None,
                    operation_id: operation_id.clone(),
                }));
                let actor = service.system_actor();
                let directive_id = match service.mutate_as(&mutation, &actor) {
                    Ok(reply) => {
                        reply.directive_id.unwrap_or_else(|| derive_id(&operation_id, directive_roles::DIRECTIVE))
                    }
                    Err(e) if e.code == WorkOutlineErrorCode::OperationConflict => {
                        derive_id(&operation_id, directive_roles::DIRECTIVE)
                    }
                    Err(e) => return Err(e.to_wire_message()),
                };
                if clause.kind == AgentsFileKind::MemoryNote {
                    let copy = WorkOutlineMutation::RecordDirectiveCopy(Box::new(RecordDirectiveCopyParams {
                        directive_id: directive_id.clone(),
                        kind: DirectiveCopyKind::ClaudeMemory,
                        locator: clause.path.clone(),
                        device_id: Some(workspace.device_id().to_owned()),
                        hash: None,
                        operation_id: format!("{operation_id}:copy"),
                    }));
                    if let Err(error) = service.mutate_as(&copy, &actor) {
                        tracing::debug!(%error, "agents import: memory copy link not written");
                    }
                }
                Written::Directive { space_id, directive_id }
            }
            ImportTargetKind::UserSkill | ImportTargetKind::UserHook => Written::Local { decision: None },
            ImportTargetKind::Unknown => return Err("This clause has no import target".to_owned()),
        };
        let written_id = match &written {
            Written::Instruction { proposal_id, .. } => Some(proposal_id.clone()),
            Written::Directive { directive_id, .. } => Some(directive_id.clone()),
            Written::Local { .. } | Written::Unknown => None,
        };
        let mut record = SpanRecord {
            id: span_id(&clause.path, &clause.content_hash),
            path: clause.path.clone(),
            start_line: clause.start_line,
            end_line: clause.end_line,
            content_hash: clause.content_hash.clone(),
            file_kind: clause.kind,
            target,
            directive_kind: directive_kind.map(|k| directive_kind_name(k).to_owned()),
            space_id: clause.space_id.clone(),
            text,
            over_budget: over_budget.clone(),
            written,
            created_at_ms: now_ms,
            suggested_placement: None,
        };
        // T6: the outcome of the clause's placement, and the suggestion to
        // show with the proposal (`suggest` mode).
        let proposed_as = match directive_kind {
            Some(kind) => format!("directive:{}", directive_kind_name(kind)),
            None => target.as_str().to_owned(),
        };
        record.suggested_placement = crate::decision_suggestions::shared(&workspace.store_root())
            .import_proposed(&clause_subject(&clause.path, &clause.content_hash), &proposed_as, now_ms)
            .map(|placement| placement.as_str().to_owned());
        let mut outcome = ProposeOutcome {
            status: "proposed",
            proposal_id: record.id.clone(),
            target,
            written_id,
            over_budget,
            remaining: 0,
        };
        ledger.spans.push(record);
        // Save the span first: completing the item must never lose it.
        self.save(&ledger)?;
        let before = ledger.clone();
        outcome.remaining = self.finish_run(service, &mut ledger, chat_id, now_ms, rescan);
        if ledger != before {
            self.save(&ledger)?;
        }
        Ok(outcome)
    }

    /// Clip `text` to its row's cap and flag a proposal that would put its
    /// level over budget (flagged, never refused). The row this proposal's
    /// `operation_id` already wrote (a retry) is not counted twice.
    #[allow(clippy::too_many_arguments)]
    fn fit(
        &self,
        service: &WorkOutlineService,
        workspace: &WorkspaceHost,
        clause: &Clause,
        worker: &WorkerRecord,
        text: String,
        operation_id: &str,
        now_ms: i64,
    ) -> (String, Option<String>) {
        let mut flags: Vec<String> = Vec::new();
        let own_proposal = derive_id(operation_id, mast_proto::roles::PROPOSAL);
        let target = clause.target();
        let cap = match target {
            ImportTargetKind::MastGlobal => mast_proto::user_config::limits::MAX_INSTRUCTION_CHARS,
            ImportTargetKind::SpaceInstruction => mast_proto::work_outline::limits::MAX_INSTRUCTION_TEXT_CHARS,
            ImportTargetKind::Directive => directive_limits::MAX_TEXT_CHARS,
            _ => usize::MAX,
        };
        let text = if text.chars().count() > cap {
            flags.push(format!("clipped to the {cap}-character limit of one entry"));
            let mut clipped: String = text.chars().take(cap - 1).collect();
            clipped.push('…');
            clipped
        } else {
            text
        };
        match target {
            ImportTargetKind::MastGlobal => {
                let snapshot = service.snapshot(&worker.space_id);
                let live = workspace.mast_global_instructions();
                let pending = pending_texts(&snapshot.instruction_proposals, ProposalTargetScope::MastGlobal, &own_proposal);
                let texts = live.iter().map(|i| i.text.as_str()).chain(pending.iter().copied()).chain([text.as_str()]);
                if let Some(error) = mast_global_budget_error(texts) {
                    flags.push(error);
                }
            }
            ImportTargetKind::SpaceInstruction => {
                let space = clause.space_id.as_deref().unwrap_or(&worker.space_id);
                let snapshot = service.snapshot(space);
                let live: usize = snapshot
                    .instructions
                    .iter()
                    .filter(|i| i.archived_at.is_none() && i.work_item_id.is_none())
                    .map(|i| i.text.chars().count())
                    .sum();
                let pending: usize = pending_texts(&snapshot.instruction_proposals, ProposalTargetScope::SpaceRoot, &own_proposal)
                    .iter()
                    .map(|t| t.chars().count())
                    .sum();
                let total = live + pending + text.chars().count();
                let budget = mast_proto::work_outline::limits::MAX_EFFECTIVE_INSTRUCTION_CHARS;
                if total > budget {
                    flags.push(format!(
                        "the Space-root instructions would be {total} characters with the pending proposals, over the {budget}-character budget"
                    ));
                }
            }
            ImportTargetKind::Directive => {
                let space = clause.space_id.as_deref().unwrap_or(&worker.space_id);
                let own = derive_id(operation_id, directive_roles::DIRECTIVE);
                let views: Vec<DirectiveView> =
                    workspace.directive_views(space, now_ms).into_iter().filter(|v| v.id != own).collect();
                if let Some(error) = directive_set_limit_error(&views) {
                    flags.push(error);
                }
            }
            _ => {}
        }
        if let Payload::Skill(skill) = &clause.payload
            && let Some(problem) = &skill.problem
        {
            flags.push(problem.clone());
        }
        (text, (!flags.is_empty()).then(|| flags.join("; ")))
    }

    /// `ReviewAgentsImport`: approve (write the `userSkills`/`userHooks` row)
    /// or reject a skill or hook proposal. Approving re-reads the source and
    /// refuses when it changed since the proposal.
    pub fn review(
        &self,
        service: &WorkOutlineService,
        workspace: &WorkspaceHost,
        proposal_id: &str,
        approve: bool,
        now_ms: i64,
    ) -> Result<AgentsImportProposalView, String> {
        let _guard = self.guard();
        let mut ledger = self.load()?;
        let index = ledger
            .spans
            .iter()
            .position(|s| s.id == proposal_id)
            .ok_or("work-outline/notFound: no such import proposal")?;
        let span = ledger.spans[index].clone();
        let Written::Local { decision } = &span.written else {
            return Err(
                "Instruction and directive proposals are reviewed under Proposed instructions and Directive changes"
                    .to_owned(),
            );
        };
        if decision.is_some() {
            return Err("This proposal was already reviewed".to_owned());
        }
        // Only the proposal's own file is read.
        let scan = scan_paths(&self.home, &self.spaces(workspace), &BTreeSet::from([span.path.clone()]));
        let decision = if approve {
            let clause = scan
                .clauses
                .iter()
                .find(|c| c.path == span.path && c.content_hash == span.content_hash)
                .ok_or("The source changed since this was proposed: run Import Agents Files again")?;
            let row_id = apply(service, workspace, clause)?;
            Decision::Approved { at_ms: now_ms, row_id }
        } else {
            Decision::Rejected { at_ms: now_ms }
        };
        ledger.spans[index].written = Written::Local { decision: Some(decision) };
        self.save(&ledger)?;
        let view = self
            .views(service, workspace, &ledger, &scan, now_ms)
            .into_iter()
            .find(|v| v.id == proposal_id)
            .ok_or("The reviewed proposal could not be read back")?;
        Ok(view)
    }
}

/// The `(path, contentHash)` of every clause a scan found.
fn current_keys(scan: &Scan) -> BTreeSet<(String, String)> {
    scan.clauses.iter().map(|c| (c.path.clone(), c.content_hash.clone())).collect()
}

fn pending_texts<'a>(
    proposals: &'a [mast_proto::work_outline_user_actions::WorkItemInstructionProposalView],
    scope: ProposalTargetScope,
    exclude_id: &str,
) -> Vec<&'a str> {
    proposals
        .iter()
        .filter(|p| p.status == InstructionProposalStatus::Pending && p.target.scope == scope && p.id != exclude_id)
        .map(|p| p.text.as_str())
        .collect()
}

fn directive_state(view: Option<&DirectiveView>) -> ImportProposalState {
    let Some(view) = view else { return ImportProposalState::Pending };
    if view.rejection.is_some() || matches!(view.status, DirectiveStatus::Rejected { .. }) {
        ImportProposalState::Rejected
    } else if view.approved {
        ImportProposalState::Approved
    } else if matches!(view.status, DirectiveStatus::Expired { .. }) {
        ImportProposalState::Lapsed
    } else {
        ImportProposalState::Pending
    }
}

/// `focus`, `task` or `decision` (the default). An imported rule is never an
/// override: an override names the instruction it suspends and lapses.
fn parse_directive_kind(kind: Option<&str>) -> Result<DirectiveKind, String> {
    match kind.map(str::trim).unwrap_or("decision") {
        "" | "decision" => Ok(DirectiveKind::Decision),
        "focus" => Ok(DirectiveKind::Focus),
        "task" => Ok(DirectiveKind::Task),
        "override" => Err("An imported rule cannot be an override (it names no instruction and lapses in 24 hours): use decision".to_owned()),
        other => Err(format!("directiveKind must be focus, task or decision, not {other:?}")),
    }
}

fn directive_kind_name(kind: DirectiveKind) -> &'static str {
    match kind {
        DirectiveKind::Focus => "focus",
        DirectiveKind::Task => "task",
        _ => "decision",
    }
}

/// Write an approved skill or hook clause, replacing the row an earlier
/// import of the same source wrote (keeping the user's settings per
/// [`REIMPORT_KEEPS_USER_SETTINGS`]). Returns the row id.
fn apply(service: &WorkOutlineService, workspace: &WorkspaceHost, clause: &Clause) -> Result<String, String> {
    let actor = service.local_user();
    let locator = clause.locator();
    let source = UserConfigSource::Import { locator: locator.clone(), content_hash: clause.content_hash.clone() };
    let from_here = |s: &UserConfigSource| matches!(s, UserConfigSource::Import { locator: l, .. } if *l == locator);
    let (skills, hooks) = workspace.user_config_rows();
    let operation_id = format!("agents-import-apply:{}", &text_hash(&format!("{locator}\n{}", clause.content_hash))[..40]);
    match &clause.payload {
        Payload::Skill(skill) => {
            if let Some(problem) = &skill.problem {
                return Err(format!("The skill cannot be stored: {problem}"));
            }
            let existing = skills.iter().find(|s| s.meta.archived_at.is_none() && from_here(&s.meta.source));
            let params = PutUserSkillParams {
                id: existing.map(|s| s.id.clone()),
                operation_id,
                name: skill.name.clone(),
                description: skill.description.clone(),
                enabled: reimport_setting(existing.is_none_or(|s| s.enabled), true),
                harnesses: reimport_setting(existing.map_or(HarnessScope::All, |s| s.harnesses.clone()), HarnessScope::All),
                files: skill
                    .files
                    .iter()
                    .map(|(path, content, executable)| SkillFileInput {
                        path: path.clone(),
                        content: content.clone(),
                        executable: *executable,
                    })
                    .collect(),
                source: Some(source),
            };
            workspace.put_user_skill(&params, &actor).map_err(|e| e.to_wire_message())
        }
        Payload::Hook(hook) => {
            // The same hook (event, matcher and command) imported before; else,
            // when the command was edited, a row of this event and matcher
            // whose hook is gone from the file now. A hook still in the file
            // is never replaced, so inserting another one leaves it alone.
            let same = hooks.iter().find(|h| h.meta.archived_at.is_none() && from_here(&h.meta.source));
            let existing = same.or_else(|| replaced_hook(&hooks, clause, hook));
            if let Some(row) = existing
                && row.command == hook.command
                && row.timeout_secs == hook.timeout_secs
            {
                return Ok(row.id.clone());
            }
            let params = CreateUserHookParams {
                operation_id,
                event: hook.event.clone(),
                matcher: hook.matcher.clone(),
                command: hook.command.clone(),
                timeout_secs: hook.timeout_secs,
                enabled: reimport_setting(existing.is_none_or(|h| h.enabled), true),
                harnesses: reimport_setting(existing.map_or(HarnessScope::All, |h| h.harnesses.clone()), HarnessScope::All),
                devices: reimport_setting(existing.map(|h| h.devices.clone()), None::<DeviceScope>),
                source: Some(source),
            };
            let id = workspace.create_user_hook(&params, &actor).map_err(|e| e.to_wire_message())?;
            if let Some(old) = existing {
                let archive = UpdateUserHookParams {
                    id: old.id.clone(),
                    enabled: None,
                    devices: None,
                    harnesses: None,
                    archived: Some(true),
                };
                workspace.update_user_hook(&archive, &actor).map_err(|e| e.to_wire_message())?;
            }
            Ok(id)
        }
        Payload::Text => Err("Only skill and hook proposals are applied here".to_owned()),
    }
}

/// The live imported row an edited hook replaces: one of the same file,
/// event and matcher whose locator is no longer in the file (its command
/// changed). The nearest by position wins. None when the file cannot be read.
fn replaced_hook<'a>(hooks: &'a [UserHook], clause: &Clause, hook: &HookPayload) -> Option<&'a UserHook> {
    let text = read_small(Path::new(&clause.path))?;
    let current: BTreeSet<String> =
        hook_clauses(Path::new(&clause.path), &text, clause.space_id.as_deref()).iter().map(Clause::locator).collect();
    let prefix = hook_group_prefix(&clause.path, hook);
    hooks
        .iter()
        .filter(|h| h.meta.archived_at.is_none())
        .filter_map(|h| match &h.meta.source {
            UserConfigSource::Import { locator, .. } if locator.starts_with(&prefix) && !current.contains(locator) => {
                let index = locator.rsplit(':').next().and_then(|i| i.parse::<usize>().ok()).unwrap_or(usize::MAX);
                Some((index.abs_diff(hook.index), h))
            }
            _ => None,
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, h)| h)
}

// ── the worker ──────────────────────────────────────────────────────────────

/// The worker chat's work item title.
pub const WORK_ITEM_TITLE: &str = "Import agents files";

/// The worker's first prompt: its job, the rules, and the clauses to propose.
pub fn worker_prompt(fresh: &[Clause], hints: &ClassificationHints) -> String {
    use std::fmt::Write as _;
    let mut prompt = String::from(
        "You are the Import Agents Files worker. Turn each clause below into exactly one proposal by calling \
         `import_propose` once per clause, with its path, startLine, endLine and contentHash exactly as listed, \
         its target as listed, and `text`: the clause condensed to a short, broad, standing policy in plain \
         words (D-86). Keep its meaning; drop examples, history and filler. Do not merge or split clauses, \
         and do not skip one: if a clause says nothing a Mast agent should follow, still propose its gist.\n\
         \n\
         - Directive clauses: set `directiveKind` to `focus` (the current focus of work), `task` (an ongoing \
         task) or `decision` (anything else; use it when unsure). Never `override`.\n\
         - Skill and hook clauses: `text` is a one-line description of what it does; the content is imported \
         as written.\n\
         - Nothing you propose is applied until the user approves it. A proposal over its budget is flagged, not \
         refused.\n\
         - `alreadyProposed` means it was proposed before; move on.\n\
         - Each answer's `remaining` counts your clauses not yet resolved. A clause is resolved once \
         proposed, or once its file changed since (that clause is refused; skip it). At 0 Mast completes your \
         work item.\n\
         \n\
         When `remaining` is 0, reply with one line (how many you proposed and how many were flagged) and stop.\n",
    );
    let shown = fresh.len().min(MAX_PROMPT_CLAUSES);
    let _ = writeln!(prompt, "\n{} clauses:", fresh.len());
    let mut by_file: BTreeMap<&str, Vec<&Clause>> = BTreeMap::new();
    for clause in &fresh[..shown] {
        by_file.entry(clause.path.as_str()).or_default().push(clause);
    }
    for (path, clauses) in by_file {
        let _ = writeln!(prompt, "\n## {path}");
        for clause in clauses {
            let _ = write!(
                prompt,
                "\n- lines {}-{}, contentHash {}, target {}",
                clause.start_line,
                clause.end_line,
                clause.content_hash,
                clause.target().as_str()
            );
            if let Some(hint) = classification_hint(clause, hints) {
                let _ = write!(prompt, " (suggested directiveKind: {})", directive_kind_name(hint));
            }
            prompt.push('\n');
            let body = match &clause.payload {
                Payload::Skill(skill) => format!(
                    "skill {:?}: {} ({} files)",
                    skill.name,
                    if skill.description.is_empty() { "no description" } else { &skill.description },
                    skill.files.len()
                ),
                _ => clause.text.clone(),
            };
            let mut shown_body: String = body.chars().take(MAX_PROMPT_TEXT_CHARS).collect();
            if body.chars().count() > MAX_PROMPT_TEXT_CHARS {
                shown_body.push('…');
            }
            let body = shown_body;
            for line in body.lines() {
                let _ = writeln!(prompt, "    {line}");
            }
        }
    }
    if fresh.len() > shown {
        let _ = writeln!(
            prompt,
            "\n{} more clauses are not listed: they are proposed when Import Agents Files runs again.",
            fresh.len() - shown
        );
    }
    prompt
}

#[cfg(test)]
mod tests;
