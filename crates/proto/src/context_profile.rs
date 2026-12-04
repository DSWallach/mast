//! Types of a Space context profile (`<space root>/.mast/context.toml`) and of
//! the tagged sections of its `.mast/AGENTS.md`. The parser and compiler are in
//! `mast-engine`'s `context_profile`; harness adapters and the settings panel
//! read these types, so they sit here and are additive.

use serde::{Deserialize, Serialize};

/// The role a profile slices for. `interactive` is a chat with no parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfileRole {
    Worker,
    Verifier,
    Reviewer,
    Coordinator,
    Lead,
    Manager,
    Title,
    Interactive,
}

impl ProfileRole {
    pub const ALL: [ProfileRole; 8] = [
        Self::Worker,
        Self::Verifier,
        Self::Reviewer,
        Self::Coordinator,
        Self::Lead,
        Self::Manager,
        Self::Title,
        Self::Interactive,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Verifier => "verifier",
            Self::Reviewer => "reviewer",
            Self::Coordinator => "coordinator",
            Self::Lead => "lead",
            Self::Manager => "manager",
            Self::Title => "title",
            Self::Interactive => "interactive",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.as_str() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SectionPriority {
    /// Dropped first when over budget.
    Low,
    Normal,
    /// Never dropped for budget.
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SectionVariant {
    Short,
    Full,
}

/// Which variant of a section a profile picks. `Auto` is short for Tier 1 and
/// full otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VariantChoice {
    #[default]
    Auto,
    Short,
    Full,
}

/// A capability name. The names are Mast's; each harness maps them and logs
/// once for a name it cannot (`Unknown` carries it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Capability {
    Shell,
    Edit,
    Search,
    Web,
    Subagents,
    Browser,
    Mcp(String),
    Unknown(String),
}

impl Capability {
    pub fn parse(name: &str) -> Self {
        match name {
            "shell" => Self::Shell,
            "edit" => Self::Edit,
            "search" => Self::Search,
            "web" => Self::Web,
            "subagents" => Self::Subagents,
            "browser" => Self::Browser,
            other => match other.strip_prefix("mcp:") {
                Some(server) if !server.is_empty() => Self::Mcp(server.to_owned()),
                _ => Self::Unknown(other.to_owned()),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsSource {
    User,
    Project,
    Local,
}

/// One profile after `[profile.default]` has been applied under it. `None`
/// means the Space did not say, so the harness keeps today's behaviour.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextProfile {
    pub budget_tokens: Option<u32>,
    /// Replaces the chat's own tier when set (1, 2 or 3).
    pub tiers: Option<u8>,
    /// Headings (case-insensitive) or `tag:<key>=<value>` entries to keep even
    /// when their tags exclude them.
    pub include: Vec<String>,
    /// Headings or `tag:<key>=<value>` entries to drop.
    pub exclude: Vec<String>,
    pub variant: VariantChoice,
    pub capabilities: Option<Vec<Capability>>,
    pub servers: Option<Vec<String>>,
    /// Narrowing only. Mast runs Claude Code with no settings files on every
    /// non-title run (D-90), so a list here is logged and ignored there.
    pub settings_sources: Option<Vec<SettingsSource>>,
    /// Narrowing only. Auto-memory is off on every Claude Code and Codex run
    /// (D-103); `true` is logged and ignored.
    pub memory_index: Option<bool>,
    /// Layer order, recorded for the settings panel; the packet order is fixed.
    pub layers: Option<Vec<String>>,
    /// False delivers no sections at all (the interactive default).
    pub deliver: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

/// A problem found while reading the two files. Parsing never fails a launch:
/// the offending tag, key or profile is ignored and reported here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileDiagnostic {
    pub severity: DiagnosticSeverity,
    /// `agents` or `context.toml`.
    pub file: String,
    /// 1-based line in `agents`; 0 when not known.
    pub line: u32,
    pub message: String,
}

/// Request for `GetSpaceContextProfile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetSpaceContextProfileParams {
    pub space_id: String,
}

/// One file update in `SaveSpaceContextProfile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextProfileFileWrite {
    pub text: String,
    /// SHA-256 hex of the file as last loaded, or `None` when it did not exist.
    #[serde(default)]
    pub expected_hash: Option<String>,
}

/// Request for `SaveSpaceContextProfile`: writes `.mast/AGENTS.md` and/or
/// `.mast/context.toml` in the Space root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSpaceContextProfileParams {
    pub space_id: String,
    #[serde(default)]
    pub agents_md: Option<ContextProfileFileWrite>,
    #[serde(default)]
    pub context_toml: Option<ContextProfileFileWrite>,
}

/// Reply for `GetSpaceContextProfile` and `SaveSpaceContextProfile`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceContextProfileFiles {
    pub space_id: String,
    #[serde(default)]
    pub agents_md: String,
    #[serde(default)]
    pub agents_exists: bool,
    #[serde(default)]
    pub agents_hash: Option<String>,
    /// Preview is truncated or lossy; the file must not be saved from the UI.
    #[serde(default)]
    pub agents_read_only: bool,
    #[serde(default)]
    pub context_toml: String,
    #[serde(default)]
    pub context_toml_exists: bool,
    #[serde(default)]
    pub context_toml_hash: Option<String>,
    #[serde(default)]
    pub context_toml_read_only: bool,
    #[serde(default)]
    pub diagnostics: Vec<ProfileDiagnostic>,
}
