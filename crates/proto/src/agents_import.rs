//! Import Agents Files (T9; D-90, D-92, D-93, D-104): the wire types of the
//! setting action, its proposals and the worker's `import_propose` tool.
//!
//! The engine reads a fixed, device-local list of agents files, splits each
//! into clauses (cited spans with a content hash), and a worker chat turns
//! each clause into one proposal. Nothing is applied until the user approves
//! it (D-93). See `docs/internal/user-config.md` § Import.

use serde::{Deserialize, Serialize};

/// What kind of agents file a clause came from. It fixes the target (D-104).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentsFileKind {
    /// `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`.
    UserInstructions,
    /// `CLAUDE.md`, `.claude/CLAUDE.md`, `AGENTS.md` in a Space folder, nested
    /// ones included.
    RepoInstructions,
    /// `.claude/rules/*` in a Space folder.
    Rule,
    /// A Claude memory note in one of the Space's memory folders.
    MemoryNote,
    /// A skill folder in `~/.claude/skills` or `<repo>/.claude/skills`.
    Skill,
    /// One command hook in a user or project `settings.json`.
    Hook,
    #[serde(other)]
    Unknown,
}

/// Where a proposal lands when it is approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImportTargetKind {
    /// A Mast-global instruction (user config).
    MastGlobal,
    /// A Space-root instruction of the clause's Space.
    SpaceInstruction,
    /// A directive at the Space root of the clause's Space.
    Directive,
    /// A `userSkills` row.
    UserSkill,
    /// A `userHooks` row.
    UserHook,
    #[serde(other)]
    Unknown,
}

impl ImportTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MastGlobal => "mastGlobal",
            Self::SpaceInstruction => "spaceInstruction",
            Self::Directive => "directive",
            Self::UserSkill => "userSkill",
            Self::UserHook => "userHook",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "mastGlobal" => Some(Self::MastGlobal),
            "spaceInstruction" => Some(Self::SpaceInstruction),
            "directive" => Some(Self::Directive),
            "userSkill" => Some(Self::UserSkill),
            "userHook" => Some(Self::UserHook),
            _ => None,
        }
    }
}

impl AgentsFileKind {
    /// The one target a clause of this kind maps to (D-104, D-92).
    pub fn target(self) -> Option<ImportTargetKind> {
        match self {
            Self::UserInstructions => Some(ImportTargetKind::MastGlobal),
            Self::RepoInstructions => Some(ImportTargetKind::SpaceInstruction),
            Self::Rule | Self::MemoryNote => Some(ImportTargetKind::Directive),
            Self::Skill => Some(ImportTargetKind::UserSkill),
            Self::Hook => Some(ImportTargetKind::UserHook),
            Self::Unknown => None,
        }
    }
}

/// Where a proposal stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImportProposalState {
    Pending,
    Approved,
    Rejected,
    /// It lapsed unreviewed. Like a rejection, it is never proposed again.
    Lapsed,
    #[serde(other)]
    Unknown,
}

/// One proposal the import made, for the review list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsImportProposalView {
    /// The import's own id (`agents-import:<hash>`).
    pub id: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content_hash: String,
    pub file_kind: AgentsFileKind,
    pub target: ImportTargetKind,
    /// `focus`, `task` or `decision` for a directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// The proposed (condensed) text.
    pub text: String,
    pub state: ImportProposalState,
    /// Why the proposal is over its level's budget; flagged, never refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_budget: Option<String>,
    /// Approved, and the cited span is no longer in the file at the recorded
    /// content: the file was edited after the import.
    #[serde(default)]
    pub source_changed: bool,
    /// The row the proposal wrote: an instruction proposal or a directive id.
    /// Skill and hook proposals live only here until approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_id: Option<String>,
    /// Where the decision model would put the clause (T6, `suggest` mode):
    /// `mastGlobal`, `spaceInstruction`, `directive:<kind>`, `skill`, `hook`
    /// or `drop`. A suggestion only; `target` is where it lands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_placement: Option<String>,
}

/// `ImportAgentsFiles` (RPC, user): scan this device's agents files and
/// start the import worker chat in `spaceId` when any clause is new.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportAgentsFilesParams {
    pub space_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportAgentsFilesReply {
    /// The worker chat; `None` when there was nothing new to import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<String>,
    /// Files read.
    pub files: u32,
    /// Clauses the worker is asked to propose. While a run is live (one per
    /// device), this is that run's count, not this scan's.
    pub new_clauses: u32,
    /// New clauses this scan found that the run does not cover (past the
    /// per-run cap, or found after the live run started): the next run
    /// proposes them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub queued_clauses: u32,
    /// Clauses already proposed (pending, approved, rejected or lapsed).
    pub already_proposed: u32,
    /// Approved proposals whose source was edited since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_changed: Vec<AgentsImportProposalView>,
    /// Sources found but not proposed (a project-level skill or hook while
    /// that is pending a decision), each with its note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedSource>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// An agents source the import found and did not propose.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkippedSource {
    pub path: String,
    pub note: String,
}

/// `ListAgentsImport` (RPC, user): every proposal the import made on this
/// device, with its current state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListAgentsImportReply {
    pub proposals: Vec<AgentsImportProposalView>,
}

/// `ReviewAgentsImport` (RPC, user): approve or reject a skill or hook
/// proposal. Instruction and directive proposals are reviewed where they
/// live (Proposed instructions, the Directive changes card).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewAgentsImportParams {
    pub proposal_id: String,
    pub approve: bool,
}
