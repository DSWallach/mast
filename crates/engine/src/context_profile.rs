//! Space context profiles: `<space root>/.mast/AGENTS.md` (sections tagged with
//! an HTML-comment line) and `<space root>/.mast/context.toml` (one
//! `[profile.<role>]` table per role). This module parses both, selects the
//! sections for `(role, tier, owned paths)`, fits them to the profile's token
//! budget and renders the text that heads layer 3 of the worker packet.
//!
//! Nothing here depends on a harness: the same two files compile to the same
//! text for every provider. Reading never fails a launch; a bad tag, key or
//! profile is ignored and reported as a [`ProfileDiagnostic`].

use std::path::{Path, PathBuf};

use mast_proto::context_profile::{
    Capability, ContextProfile, DiagnosticSeverity, ProfileDiagnostic, ProfileRole, SectionPriority, SectionVariant,
    SettingsSource, VariantChoice,
};
use mast_proto::token_usage::UsageDiagnostic;

use crate::context_slice::{estimate_tokens, scope_intersects_paths, PacketTier};

/// Directory under the Space (or worktree) root that holds the two files.
pub const PROFILE_DIR: &str = ".mast";
pub const AGENTS_FILE: &str = "AGENTS.md";
pub const PROFILE_FILE: &str = "context.toml";
/// Largest file read; the rest is ignored with a warning.
pub const MAX_FILE_BYTES: usize = 64 * 1024;
/// Category of the per-section `diagnostics` rows.
pub const DIAGNOSTIC_CATEGORY: &str = "context_profile";

/// The slice's default budget: half the packet cap of the tier, so the other
/// three layers keep the rest.
pub fn default_budget_tokens(tier: PacketTier) -> u32 {
    tier.packet_cap_tokens() / 2
}

// ---------------------------------------------------------------------------
// AGENTS.md
// ---------------------------------------------------------------------------

/// One tagged section of an `AGENTS.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSection {
    /// Heading text without the `#` marks.
    pub title: String,
    pub level: usize,
    /// Roles it is for; `None` is every role. An empty list matches nobody.
    pub roles: Option<Vec<ProfileRole>>,
    /// Tiers it is for; `None` is every tier.
    pub tiers: Option<Vec<u8>>,
    pub priority: SectionPriority,
    pub variant: Option<SectionVariant>,
    /// Path globs; kept only when the item's owned paths intersect.
    pub paths: Vec<String>,
    /// Heading line plus body, tag line removed, trimmed.
    pub text: String,
}

impl AgentSection {
    fn key(&self) -> String {
        self.title.to_lowercase()
    }

    pub fn slug(&self) -> String {
        slugify(&self.title)
    }
}

fn slugify(title: &str) -> String {
    let mut slug = String::new();
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            slug.extend(ch.to_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

fn warn(file: &str, line: usize, message: impl Into<String>) -> ProfileDiagnostic {
    ProfileDiagnostic { severity: DiagnosticSeverity::Warning, file: file.to_owned(), line: line as u32, message: message.into() }
}

/// Split `a,b,{c,d}/x` at top-level commas.
fn split_list(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let (mut depth, mut current) = (0usize, String::new());
    for ch in value.chars() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    parts.push(current);
    parts.into_iter().map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
}

fn parse_tag_line(line: &str, line_no: usize, out: &mut Vec<ProfileDiagnostic>) -> Option<Tags> {
    let inner = line.trim().strip_prefix("<!--")?.trim_start().strip_prefix("mast:")?;
    let Some(inner) = inner.trim_end().strip_suffix("-->") else {
        out.push(warn("agents", line_no, "tag line has no closing `-->`; section left untagged"));
        return None;
    };
    let mut tags = Tags::default();
    for token in inner.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            out.push(warn("agents", line_no, format!("tag `{token}` is not key=value; ignored")));
            continue;
        };
        let values = split_list(value);
        match key {
            "roles" => {
                let mut roles = Vec::new();
                let mut all = false;
                for name in &values {
                    match (name.as_str(), ProfileRole::parse(name)) {
                        ("all", _) => all = true,
                        (_, Some(role)) => roles.push(role),
                        _ => out.push(warn("agents", line_no, format!("unknown role `{name}`"))),
                    }
                }
                tags.roles = if all { None } else { Some(roles) };
            }
            "tiers" => {
                let mut tiers = Vec::new();
                let mut all = false;
                for name in &values {
                    match name.as_str() {
                        "all" => all = true,
                        "1" | "2" | "3" => tiers.push(name.parse().unwrap_or(2)),
                        _ => out.push(warn("agents", line_no, format!("unknown tier `{name}`"))),
                    }
                }
                tags.tiers = if all { None } else { Some(tiers) };
            }
            "priority" => match value {
                "high" => tags.priority = SectionPriority::High,
                "normal" => tags.priority = SectionPriority::Normal,
                "low" => tags.priority = SectionPriority::Low,
                _ => out.push(warn("agents", line_no, format!("unknown priority `{value}`"))),
            },
            "variant" => match value {
                "short" => tags.variant = Some(SectionVariant::Short),
                "full" => tags.variant = Some(SectionVariant::Full),
                _ => out.push(warn("agents", line_no, format!("unknown variant `{value}`"))),
            },
            "paths" => tags.paths = values,
            _ => out.push(warn("agents", line_no, format!("unknown tag key `{key}`; ignored"))),
        }
    }
    Some(tags)
}

struct Tags {
    roles: Option<Vec<ProfileRole>>,
    tiers: Option<Vec<u8>>,
    priority: SectionPriority,
    variant: Option<SectionVariant>,
    paths: Vec<String>,
}

impl Default for Tags {
    fn default() -> Self {
        Self { roles: None, tiers: None, priority: SectionPriority::Normal, variant: None, paths: Vec::new() }
    }
}

/// Sections of an `AGENTS.md`: split at `#` and `##` headings outside fenced
/// code. Text before the first heading is not a section. Deeper headings
/// belong to their section.
pub fn parse_agents(text: &str) -> (Vec<AgentSection>, Vec<ProfileDiagnostic>) {
    let mut diagnostics = Vec::new();
    // (level, title, first line number, lines)
    let mut raw: Vec<(usize, String, usize, Vec<&str>)> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let run = trimmed.chars().next().filter(|c| *c == '`' || *c == '~').map(|c| (c, trimmed.chars().take_while(|x| *x == c).count())).filter(|(_, n)| *n >= 3);
        match (fence, run) {
            (None, Some(open)) => fence = Some(open),
            (Some((c, n)), Some((d, m))) if c == d && m >= n => fence = None,
            (None, None) => {
                let level = trimmed.chars().take_while(|c| *c == '#').count();
                let title = trimmed[level..].trim().trim_end_matches('#').trim();
                if (1..=2).contains(&level) && line.len() - trimmed.len() < 4 && trimmed[level..].starts_with([' ', '\t']) && !title.is_empty() {
                    raw.push((level, title.to_owned(), index + 1, vec![line]));
                    continue;
                }
            }
            _ => {}
        }
        if let Some(current) = raw.last_mut() {
            current.3.push(line);
        }
    }
    let mut sections = Vec::new();
    for (level, title, line_no, mut lines) in raw {
        let mut tags = Tags::default();
        if let Some(position) = lines.iter().skip(1).position(|l| !l.trim().is_empty()).map(|p| p + 1) {
            let candidate = lines[position];
            if candidate.trim_start().starts_with("<!--") && candidate.contains("mast:") {
                if let Some(parsed) = parse_tag_line(candidate, line_no + position, &mut diagnostics) {
                    tags = parsed;
                }
                lines.remove(position);
            }
        }
        sections.push(AgentSection {
            title,
            level,
            roles: tags.roles,
            tiers: tags.tiers,
            priority: tags.priority,
            variant: tags.variant,
            paths: tags.paths,
            text: lines.join("\n").trim().to_owned(),
        });
    }
    (sections, diagnostics)
}

/// Concatenate layers (Space root, then project, then item): a later section
/// with the same title and variant replaces the earlier one in place.
pub fn merge_sections(layers: Vec<Vec<AgentSection>>) -> Vec<AgentSection> {
    let mut merged: Vec<AgentSection> = Vec::new();
    for section in layers.into_iter().flatten() {
        match merged.iter().position(|m| m.key() == section.key() && m.variant == section.variant) {
            Some(index) => merged[index] = section,
            None => merged.push(section),
        }
    }
    merged
}

// ---------------------------------------------------------------------------
// context.toml
// ---------------------------------------------------------------------------

/// Every profile of a Space, with `[profile.default]` already applied under
/// each role's own table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileSet {
    default: Option<ContextProfile>,
    roles: Vec<(ProfileRole, ContextProfile)>,
}

impl ProfileSet {
    /// The profile for `role`. A role with no table inherits `[profile.default]`.
    /// With no file at all, `interactive` delivers nothing (C1) and every other
    /// role gets the default of an empty profile (sliced, tier defaults).
    pub fn for_role(&self, role: ProfileRole) -> ContextProfile {
        if let Some((_, profile)) = self.roles.iter().find(|(r, _)| *r == role) {
            return profile.clone();
        }
        if role == ProfileRole::Interactive {
            return ContextProfile { deliver: false, ..Default::default() };
        }
        self.default.clone().unwrap_or_else(|| ContextProfile { deliver: true, ..Default::default() })
    }

    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.roles.is_empty()
    }
}

fn string_list(value: &toml::Value, key: &str, out: &mut Vec<ProfileDiagnostic>) -> Option<Vec<String>> {
    let Some(array) = value.as_array() else {
        out.push(warn("context.toml", 0, format!("`{key}` must be a list of strings; ignored")));
        return None;
    };
    let mut items = Vec::new();
    for item in array {
        match item.as_str() {
            Some(text) => items.push(text.to_owned()),
            None => out.push(warn("context.toml", 0, format!("`{key}` has a non-string entry; skipped"))),
        }
    }
    Some(items)
}

fn parse_profile(table: &toml::Table, role: &str, out: &mut Vec<ProfileDiagnostic>) -> ContextProfile {
    let mut profile = ContextProfile { deliver: role != "interactive", ..Default::default() };
    for (key, value) in table {
        match key.as_str() {
            "budget_tokens" => match value.as_integer().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0) {
                Some(n) => profile.budget_tokens = Some(n),
                None => out.push(warn("context.toml", 0, format!("profile.{role}.budget_tokens must be a positive integer; ignored"))),
            },
            "tiers" => match value.as_integer().filter(|n| (1..=3).contains(n)) {
                Some(n) => profile.tiers = Some(n as u8),
                None => out.push(warn("context.toml", 0, format!("profile.{role}.tiers must be 1, 2 or 3; ignored"))),
            },
            "variant" => match value.as_str() {
                Some("auto") => profile.variant = VariantChoice::Auto,
                Some("short") => profile.variant = VariantChoice::Short,
                Some("full") => profile.variant = VariantChoice::Full,
                _ => out.push(warn("context.toml", 0, format!("profile.{role}.variant must be auto, short or full; ignored"))),
            },
            "deliver" => match value.as_bool() {
                Some(flag) => profile.deliver = flag,
                None => out.push(warn("context.toml", 0, format!("profile.{role}.deliver must be true or false; ignored"))),
            },
            "memory_index" => match value.as_bool().or_else(|| value.as_str().map(|s| s == "on")) {
                Some(flag) => profile.memory_index = Some(flag),
                None => out.push(warn("context.toml", 0, format!("profile.{role}.memory_index must be on or off; ignored"))),
            },
            "capabilities" => {
                profile.capabilities = string_list(value, "capabilities", out).map(|names| names.iter().map(|n| Capability::parse(n)).collect());
            }
            "servers" => profile.servers = string_list(value, "servers", out),
            "layers" => profile.layers = string_list(value, "layers", out),
            "settings_sources" => {
                profile.settings_sources = string_list(value, "settings_sources", out).map(|names| {
                    names
                        .iter()
                        .filter_map(|name| match name.as_str() {
                            "user" => Some(SettingsSource::User),
                            "project" => Some(SettingsSource::Project),
                            "local" => Some(SettingsSource::Local),
                            other => {
                                out.push(warn("context.toml", 0, format!("unknown settings source `{other}`; skipped")));
                                None
                            }
                        })
                        .collect()
                });
            }
            "sections" => match value.as_table() {
                Some(sections) => {
                    for (name, list) in sections {
                        let target = match name.as_str() {
                            "include" => &mut profile.include,
                            "exclude" => &mut profile.exclude,
                            other => {
                                out.push(warn("context.toml", 0, format!("profile.{role}.sections.{other} is not include or exclude; ignored")));
                                continue;
                            }
                        };
                        *target = string_list(list, name, out).unwrap_or_default();
                    }
                }
                None => out.push(warn("context.toml", 0, format!("profile.{role}.sections must be a table with include and exclude; ignored"))),
            },
            other => out.push(warn("context.toml", 0, format!("unknown key `{other}` in profile.{role}; ignored"))),
        }
    }
    profile
}

/// Apply `over` on top of `base`: any field `over` set wins. `include` and
/// `exclude` of the role replace the default's when the role names them.
fn overlay(base: &ContextProfile, over: &ContextProfile, set: &toml::Table) -> ContextProfile {
    let has = |key: &str| set.contains_key(key);
    let sections = set.get("sections").and_then(|v| v.as_table());
    let mut merged = base.clone();
    if has("budget_tokens") { merged.budget_tokens = over.budget_tokens.or(merged.budget_tokens); }
    if has("tiers") { merged.tiers = over.tiers.or(merged.tiers); }
    if has("variant") { merged.variant = over.variant; }
    if has("deliver") { merged.deliver = over.deliver; }
    if has("capabilities") { merged.capabilities = over.capabilities.clone().or(merged.capabilities); }
    if has("servers") { merged.servers = over.servers.clone().or(merged.servers); }
    if has("settings_sources") { merged.settings_sources = over.settings_sources.clone().or(merged.settings_sources); }
    if has("memory_index") { merged.memory_index = over.memory_index.or(merged.memory_index); }
    if has("layers") { merged.layers = over.layers.clone().or(merged.layers); }
    if sections.is_some_and(|s| s.contains_key("include")) { merged.include = over.include.clone(); }
    if sections.is_some_and(|s| s.contains_key("exclude")) { merged.exclude = over.exclude.clone(); }
    merged
}

/// Parse `context.toml`. A file that is not valid TOML yields an empty set and
/// one error diagnostic; the Space then behaves as if it had no profile file.
pub fn parse_profiles(text: &str) -> (ProfileSet, Vec<ProfileDiagnostic>) {
    let mut diagnostics = Vec::new();
    let root: toml::Table = match text.parse() {
        Ok(table) => table,
        Err(error) => {
            diagnostics.push(ProfileDiagnostic {
                severity: DiagnosticSeverity::Error,
                file: "context.toml".to_owned(),
                line: 0,
                message: format!("not valid TOML, profiles ignored: {}", error.message()),
            });
            return (ProfileSet::default(), diagnostics);
        }
    };
    for key in root.keys().filter(|k| *k != "profile") {
        diagnostics.push(warn("context.toml", 0, format!("unknown top-level key `{key}`; ignored")));
    }
    let Some(profiles) = root.get("profile").and_then(|v| v.as_table()) else {
        if root.contains_key("profile") {
            diagnostics.push(warn("context.toml", 0, "`profile` must hold [profile.<role>] tables; ignored"));
        }
        return (ProfileSet::default(), diagnostics);
    };
    let mut set = ProfileSet::default();
    let default_table = profiles.get("default").and_then(|v| v.as_table());
    let default_base = ContextProfile { deliver: true, ..Default::default() };
    if let Some(table) = default_table {
        let parsed = parse_profile(table, "default", &mut diagnostics);
        set.default = Some(overlay(&default_base, &parsed, table));
    }
    for (name, value) in profiles {
        if name == "default" {
            continue;
        }
        let (Some(role), Some(table)) = (ProfileRole::parse(name), value.as_table()) else {
            diagnostics.push(warn("context.toml", 0, format!("`profile.{name}` is not a role table; ignored")));
            continue;
        };
        let parsed = parse_profile(table, name, &mut diagnostics);
        // Interactive never inherits the default's delivery: it must opt in.
        let base = match (&set.default, role) {
            (Some(default), ProfileRole::Interactive) => ContextProfile { deliver: false, ..default.clone() },
            (Some(default), _) => default.clone(),
            (None, ProfileRole::Interactive) => ContextProfile { deliver: false, ..Default::default() },
            (None, _) => default_base.clone(),
        };
        set.roles.push((role, overlay(&base, &parsed, table)));
    }
    (set, diagnostics)
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// The text of the two files, first found under the ordered roots (the item's
/// worktree root first, then the Space root).
#[derive(Debug, Clone, Default)]
pub struct ProfileFiles {
    pub agents: Option<String>,
    pub profiles: Option<String>,
    pub diagnostics: Vec<ProfileDiagnostic>,
}

fn read_capped(path: &Path, file: &str, out: &mut Vec<ProfileDiagnostic>) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > MAX_FILE_BYTES {
        out.push(warn(file, 0, format!("file is {} bytes; only the first {MAX_FILE_BYTES} are read", bytes.len())));
    }
    let bytes = &bytes[..bytes.len().min(MAX_FILE_BYTES)];
    Some(String::from_utf8_lossy(bytes).into_owned())
}

pub fn load_files(roots: &[PathBuf]) -> ProfileFiles {
    let mut files = ProfileFiles::default();
    for root in roots {
        let dir = root.join(PROFILE_DIR);
        if files.agents.is_none() {
            files.agents = read_capped(&dir.join(AGENTS_FILE), "agents", &mut files.diagnostics);
        }
        if files.profiles.is_none() {
            files.profiles = read_capped(&dir.join(PROFILE_FILE), "context.toml", &mut files.diagnostics);
        }
    }
    files
}

// ---------------------------------------------------------------------------
// Compile
// ---------------------------------------------------------------------------

/// What a slice is compiled for.
#[derive(Debug, Clone)]
pub struct CompileInputs<'a> {
    pub sections: &'a [AgentSection],
    pub profile: &'a ContextProfile,
    pub role: ProfileRole,
    pub tier: PacketTier,
    pub owned_paths: &'a [String],
    /// Whether the chat's catalog lists `context_read_slice`. The dropped
    /// index is left out when it does not (and always for `title`).
    pub read_slice_available: bool,
}

/// Why a section is not in the slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    Role,
    Tier,
    Paths,
    Excluded,
    /// The other variant of the same heading was chosen.
    Variant,
    LowPriority,
    NormalPriority,
}

impl DropReason {
    fn label(self) -> &'static str {
        match self {
            Self::Role => "otherRole",
            Self::Tier => "otherTier",
            Self::Paths => "pathsDoNotIntersect",
            Self::Excluded => "excluded",
            Self::Variant => "otherVariant",
            Self::LowPriority => "overBudgetLow",
            Self::NormalPriority => "overBudgetNormal",
        }
    }
}

/// One section's fate, for the `diagnostics` rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionUse {
    pub title: String,
    pub variant: Option<SectionVariant>,
    pub bytes: usize,
    pub kept: bool,
    pub reason: Option<DropReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledSlice {
    /// The text that heads layer 3; empty delivers nothing.
    pub text: String,
    pub tokens: u32,
    pub budget_tokens: u32,
    /// Only high-priority sections remain and the slice is still over budget.
    pub over_budget: bool,
    pub uses: Vec<SectionUse>,
    /// Unique headings not in the slice, in file order.
    pub dropped: Vec<String>,
}

fn matches_entry(section: &AgentSection, entry: &str) -> bool {
    if let Some(tag) = entry.strip_prefix("tag:") {
        let Some((key, value)) = tag.split_once('=') else { return false };
        let (key, value) = (key.trim(), value.trim());
        return match key {
            "roles" => section.roles.as_ref().is_none_or(|roles| roles.iter().any(|r| r.as_str() == value)),
            "tiers" => section.tiers.as_ref().is_none_or(|tiers| tiers.iter().any(|t| t.to_string() == value)),
            "priority" => match value {
                "high" => section.priority == SectionPriority::High,
                "normal" => section.priority == SectionPriority::Normal,
                "low" => section.priority == SectionPriority::Low,
                _ => false,
            },
            "variant" => match value {
                "short" => section.variant == Some(SectionVariant::Short),
                "full" => section.variant == Some(SectionVariant::Full),
                _ => false,
            },
            _ => false,
        };
    }
    section.title.eq_ignore_ascii_case(entry.trim()) || section.slug() == slugify(entry)
}

fn render(bodies: &[&AgentSection], dropped: &[String], footer: bool) -> String {
    let mut text = bodies.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join("\n");
    if footer && !dropped.is_empty() {
        let lead = if text.is_empty() { "" } else { "\n\n" };
        text.push_str(&format!("{lead}[Dropped sections available via context_read_slice agents:<heading>: {}]\n", dropped.join(", ")));
    } else if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// Compile the slice for one chat. Order of work: role, tier, path and
/// exclusion filters; one variant per heading; then, while over budget, drop
/// `low` sections, switch full variants to short, drop `normal` sections.
/// `high` sections are never dropped for budget.
pub fn compile(inputs: &CompileInputs<'_>) -> CompiledSlice {
    let budget = inputs.profile.budget_tokens.unwrap_or_else(|| default_budget_tokens(inputs.tier));
    let empty = |uses: Vec<SectionUse>| CompiledSlice { text: String::new(), tokens: 0, budget_tokens: budget, over_budget: false, uses, dropped: Vec::new() };
    if !inputs.profile.deliver {
        return empty(Vec::new());
    }
    let tier = inputs.profile.tiers.unwrap_or(match inputs.tier {
        PacketTier::Tier1 => 1,
        PacketTier::Tier2 => 2,
        PacketTier::Tier3 => 3,
    });
    let footer = inputs.read_slice_available && inputs.role != ProfileRole::Title;
    let sections = inputs.sections;
    let profile = inputs.profile;
    let reject = |s: &AgentSection, check_tier: bool| -> Option<DropReason> {
        if profile.exclude.iter().any(|e| matches_entry(s, e)) {
            return Some(DropReason::Excluded);
        }
        if profile.include.iter().any(|e| matches_entry(s, e)) {
            return None;
        }
        if s.roles.as_ref().is_some_and(|roles| !roles.contains(&inputs.role)) {
            return Some(DropReason::Role);
        }
        if check_tier && s.tiers.as_ref().is_some_and(|tiers| !tiers.contains(&tier)) {
            return Some(DropReason::Tier);
        }
        if !scope_intersects_paths(&s.paths, inputs.owned_paths) {
            return Some(DropReason::Paths);
        }
        None
    };
    let want = match profile.variant {
        VariantChoice::Short => SectionVariant::Short,
        VariantChoice::Full => SectionVariant::Full,
        VariantChoice::Auto if tier == 1 => SectionVariant::Short,
        VariantChoice::Auto => SectionVariant::Full,
    };

    // chosen[i] = Some(index of the member kept for the group) per group leader.
    let mut chosen: Vec<usize> = Vec::new();
    let mut reasons: Vec<Option<DropReason>> = vec![None; sections.len()];
    let mut seen: Vec<String> = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        let key = section.key();
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        let members: Vec<usize> = (index..sections.len()).filter(|i| sections[*i].key() == key).collect();
        let has_variants = members.iter().any(|i| sections[*i].variant.is_some());
        // A variant pair is gated by role and paths; the tier tag only picks
        // the default variant, so a profile can switch it.
        let usable: Vec<usize> = members.iter().copied().filter(|i| reject(&sections[*i], !has_variants).is_none()).collect();
        let tier_ok = members.iter().any(|i| reject(&sections[*i], true).is_none());
        let pick = if !tier_ok {
            None
        } else {
            usable
                .iter()
                .copied()
                .find(|i| sections[*i].variant == Some(want))
                .or_else(|| usable.iter().copied().find(|i| sections[*i].variant.is_none()))
                .or_else(|| usable.first().copied())
        };
        match pick {
            Some(i) => {
                chosen.push(i);
                for m in members.iter().filter(|m| **m != i) {
                    reasons[*m] = Some(DropReason::Variant);
                }
            }
            None => {
                for m in &members {
                    reasons[*m] = reject(&sections[*m], true).or(Some(DropReason::Tier));
                }
            }
        }
    }
    chosen.sort_unstable();

    let dropped_titles = |chosen: &[usize]| -> Vec<String> {
        let kept: Vec<String> = chosen.iter().map(|i| sections[*i].key()).collect();
        let mut titles: Vec<String> = Vec::new();
        for section in sections {
            if !kept.contains(&section.key()) && !titles.iter().any(|t: &String| t.to_lowercase() == section.key()) {
                titles.push(section.title.clone());
            }
        }
        titles
    };
    let text_of = |chosen: &[usize]| {
        let bodies: Vec<&AgentSection> = chosen.iter().map(|i| &sections[*i]).collect();
        render(&bodies, &dropped_titles(chosen), footer)
    };

    let mut over_budget = false;
    while estimate_tokens(&text_of(&chosen)) > budget {
        let last_with = |priority: SectionPriority| chosen.iter().rposition(|i| sections[*i].priority == priority);
        if let Some(position) = last_with(SectionPriority::Low) {
            reasons[chosen[position]] = Some(DropReason::LowPriority);
            chosen.remove(position);
            continue;
        }
        // Switch the full variant with the largest saving to its short sibling.
        let switch = chosen
            .iter()
            .enumerate()
            .filter(|(_, i)| sections[**i].variant == Some(SectionVariant::Full))
            .filter_map(|(position, i)| {
                let key = sections[*i].key();
                let short = (0..sections.len()).find(|s| {
                    sections[*s].key() == key && sections[*s].variant == Some(SectionVariant::Short) && reject(&sections[*s], false).is_none()
                })?;
                let saved = sections[*i].text.len().checked_sub(sections[short].text.len())?;
                (saved > 0).then_some((saved, position, short))
            })
            .max_by_key(|(saved, ..)| *saved);
        if let Some((_, position, short)) = switch {
            reasons[chosen[position]] = Some(DropReason::Variant);
            reasons[short] = None;
            chosen[position] = short;
            continue;
        }
        if let Some(position) = last_with(SectionPriority::Normal) {
            reasons[chosen[position]] = Some(DropReason::NormalPriority);
            chosen.remove(position);
            continue;
        }
        over_budget = true;
        break;
    }

    let text = text_of(&chosen);
    let uses = sections
        .iter()
        .enumerate()
        .map(|(index, section)| {
            let kept = chosen.contains(&index);
            SectionUse {
                title: section.title.clone(),
                variant: section.variant,
                bytes: section.text.len(),
                kept,
                reason: if kept { None } else { reasons[index].or(Some(DropReason::Tier)) },
            }
        })
        .collect();
    CompiledSlice { tokens: estimate_tokens(&text), text, budget_tokens: budget, over_budget, uses, dropped: dropped_titles(&chosen) }
}

/// The `diagnostics` rows of one compile: one per section plus a total, all
/// in the `context_profile` category.
pub fn usage_diagnostics(slice: &CompiledSlice) -> Vec<UsageDiagnostic> {
    let mut rows: Vec<UsageDiagnostic> = slice
        .uses
        .iter()
        .map(|used| UsageDiagnostic {
            id: format!("{DIAGNOSTIC_CATEGORY}:{}{}", slugify(&used.title), match used.variant {
                Some(SectionVariant::Short) => ":short",
                Some(SectionVariant::Full) => ":full",
                None => "",
            }),
            category: DIAGNOSTIC_CATEGORY.to_owned(),
            label: used.title.clone(),
            bytes: if used.kept { used.bytes as u64 } else { 0 },
            stage: match used.reason {
                None => "kept".to_owned(),
                Some(reason) => format!("dropped:{}", reason.label()),
            },
            method: "bytesOnly".to_owned(),
            ..Default::default()
        })
        .collect();
    rows.push(UsageDiagnostic {
        id: format!("{DIAGNOSTIC_CATEGORY}:total"),
        category: DIAGNOSTIC_CATEGORY.to_owned(),
        label: "Context profile slice".to_owned(),
        bytes: slice.text.len() as u64,
        stage: "compiled".to_owned(),
        method: "bytesOnly".to_owned(),
        ..Default::default()
    });
    rows
}

// ---------------------------------------------------------------------------
// context_read_slice agents:<heading>
// ---------------------------------------------------------------------------

/// A section read through `context_read_slice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsRead {
    pub title: String,
    pub text: String,
    pub tokens: u32,
}

/// The `agents:<heading>` read: any section of the merged file, in or out of
/// the slice. The full variant is returned when a heading has both. With no
/// heading, the list of headings.
pub fn read_agents(sections: &[AgentSection], heading: Option<&str>) -> Result<AgentsRead, String> {
    let titles = || {
        let mut titles: Vec<&str> = Vec::new();
        for section in sections {
            if !titles.iter().any(|t| t.eq_ignore_ascii_case(&section.title)) {
                titles.push(section.title.as_str());
            }
        }
        titles
    };
    let Some(heading) = heading else {
        let text = titles().join("\n");
        return Ok(AgentsRead { tokens: estimate_tokens(&text), title: "agents".to_owned(), text });
    };
    let found: Vec<&AgentSection> = sections.iter().filter(|s| matches_entry(s, heading)).collect();
    let pick = found.iter().find(|s| s.variant != Some(SectionVariant::Short)).or(found.first());
    match pick {
        Some(section) => Ok(AgentsRead { title: section.title.clone(), tokens: estimate_tokens(&section.text), text: section.text.clone() }),
        None if sections.is_empty() => Err("this Space has no .mast/AGENTS.md".to_owned()),
        None => Err(format!("no section named {heading:?}; headings: {}", titles().join(", "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENTS: &str = include_str!("../tests/fixtures/context_profile/AGENTS.md");
    const PROFILES: &str = include_str!("../tests/fixtures/context_profile/context.toml");

    fn compiled(role: ProfileRole, tier: PacketTier, owned: &[&str], budget: Option<u32>, read_slice: bool) -> CompiledSlice {
        let (sections, _) = parse_agents(AGENTS);
        let (profiles, _) = parse_profiles(PROFILES);
        let mut profile = profiles.for_role(role);
        if budget.is_some() {
            profile.budget_tokens = budget;
        }
        let owned: Vec<String> = owned.iter().map(|p| (*p).to_owned()).collect();
        compile(&CompileInputs { sections: &sections, profile: &profile, role, tier, owned_paths: &owned, read_slice_available: read_slice })
    }

    fn titles(slice: &CompiledSlice) -> Vec<String> {
        slice.uses.iter().filter(|u| u.kept).map(|u| format!("{}{}", u.title, u.variant.map_or("", |v| if v == SectionVariant::Short { " (short)" } else { " (full)" }))).collect()
    }

    #[test]
    fn sections_split_at_headings_outside_fences_and_the_tag_line_is_removed() {
        let (sections, diagnostics) = parse_agents(AGENTS);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let names: Vec<&str> = sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(names, ["Space Rules", "Crate Map", "Git Habits", "Git Habits", "Build Slots", "Storage Contracts", "Review Rules", "Code Fence Example"]);
        assert!(sections[7].text.contains("# Not A Heading"));
        assert!(!sections[0].text.contains("mast:"), "{}", sections[0].text);
        assert!(sections[0].text.starts_with("# Space Rules\nRead the plan"));
        assert_eq!(sections[5].paths, ["crates/core/**", "crates/store/{db,sync}/**"], "braces survive the comma split");
        assert_eq!(sections[2].variant, Some(SectionVariant::Short));
        assert_eq!(sections[1].priority, SectionPriority::Low);
    }

    #[test]
    fn bad_tags_are_reported_and_never_fail() {
        let (sections, diagnostics) = parse_agents("## A\n<!-- mast: roles=worker,wizard tiers=9 bogus=1 priority=urgent -->\nbody\n## B\n<!-- mast: roles=all\nbody\n");
        assert_eq!(sections.len(), 2);
        let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        for expected in ["unknown role `wizard`", "unknown tier `9`", "unknown tag key `bogus`", "unknown priority `urgent`", "no closing"] {
            assert!(messages.iter().any(|m| m.contains(expected)), "{expected} in {messages:?}");
        }
        assert_eq!(sections[0].roles, Some(vec![ProfileRole::Worker]));
        assert_eq!(diagnostics.iter().find(|d| d.message.contains("no closing")).unwrap().line, 5);
    }

    #[test]
    fn tier_one_sections_appear_only_in_tier_one_slices() {
        let one = compiled(ProfileRole::Worker, PacketTier::Tier1, &[], None, true);
        let two = compiled(ProfileRole::Worker, PacketTier::Tier2, &[], None, true);
        assert!(titles(&one).contains(&"Git Habits (short)".to_owned()));
        assert!(!titles(&one).contains(&"Crate Map".to_owned()), "tiers=2,3 only");
        assert!(titles(&two).contains(&"Git Habits (full)".to_owned()));
        assert!(!one.text.contains("Rebase onto"));
        assert!(two.text.contains("Rebase onto"));
        assert!(!two.text.contains("no force pushes"));
    }

    #[test]
    fn path_scoped_sections_need_intersecting_owned_paths() {
        let none = compiled(ProfileRole::Worker, PacketTier::Tier2, &["crates/ui/src/a.rs"], None, true);
        assert!(!none.text.contains("Stored ids"));
        let hit = compiled(ProfileRole::Worker, PacketTier::Tier2, &["crates/store/sync/log.rs"], None, true);
        assert!(hit.text.contains("Stored ids"));
        let dir = compiled(ProfileRole::Worker, PacketTier::Tier2, &["crates/core"], None, true);
        assert!(dir.text.contains("Stored ids"), "an owned directory reaches the glob under it");
    }

    #[test]
    fn roles_are_sliced_and_excludes_win() {
        let reviewer = compiled(ProfileRole::Reviewer, PacketTier::Tier2, &[], None, true);
        assert!(reviewer.text.contains("Cite file and line"));
        assert!(!reviewer.text.contains("shared builder"));
        let worker = compiled(ProfileRole::Worker, PacketTier::Tier2, &[], None, true);
        assert!(!worker.text.contains("Not A Heading"), "excluded by the worker profile");
        assert!(worker.uses.iter().any(|u| u.title == "Code Fence Example" && u.reason == Some(DropReason::Excluded)));
    }

    #[test]
    fn a_slice_over_budget_drops_low_then_switches_to_short_then_drops_normal() {
        let full = compiled(ProfileRole::Worker, PacketTier::Tier2, &[], Some(10_000), true);
        assert!(titles(&full).contains(&"Crate Map".to_owned()));
        let no_low = compiled(ProfileRole::Worker, PacketTier::Tier2, &[], Some(full.tokens - 1), true);
        assert!(!titles(&no_low).contains(&"Crate Map".to_owned()));
        assert!(no_low.uses.iter().any(|u| u.title == "Crate Map" && u.reason == Some(DropReason::LowPriority)));
        assert!(titles(&no_low).contains(&"Git Habits (full)".to_owned()), "low went first, variants untouched");
        let tight = compiled(ProfileRole::Worker, PacketTier::Tier2, &[], Some(no_low.tokens - 1), true);
        assert!(titles(&tight).contains(&"Git Habits (short)".to_owned()), "{:?}", titles(&tight));
        assert!(tight.tokens <= tight.budget_tokens);
        let tiny = compiled(ProfileRole::Worker, PacketTier::Tier2, &[], Some(20), true);
        assert!(tiny.over_budget, "high sections stay even over budget");
        assert_eq!(titles(&tiny), ["Space Rules", "Git Habits (short)"]);
        assert!(tiny.dropped.contains(&"Build Slots".to_owned()));
        assert!(tiny.text.contains("[Dropped sections available via context_read_slice agents:<heading>: "), "{}", tiny.text);
        assert!(!tiny.dropped.contains(&"Git Habits".to_owned()), "a kept variant is not dropped");
    }

    #[test]
    fn the_dropped_index_follows_the_audit_recipe_and_is_suppressed_without_the_tool() {
        let slice = compiled(ProfileRole::Worker, PacketTier::Tier1, &[], None, true);
        assert_eq!(
            slice.text,
            "# Space Rules\nRead the plan before editing. Keep commits small.\n\
             ## Git Habits\nOne branch per task; no force pushes.\n\
             ## Build Slots\nRun builds on the shared builder, one job per slot.\n\
             \n\n[Dropped sections available via context_read_slice agents:<heading>: Crate Map, Storage Contracts, Review Rules, Code Fence Example]\n"
                .replace("\n\n\n\n", "\n\n")
        );
        let silent = compiled(ProfileRole::Worker, PacketTier::Tier1, &[], None, false);
        assert!(!silent.text.contains("Dropped sections"));
        assert!(silent.text.ends_with("per slot.\n"));
        let title = compiled(ProfileRole::Title, PacketTier::Tier1, &[], None, true);
        assert!(title.text.is_empty() || !title.text.contains("Dropped"));
    }

    #[test]
    fn interactive_delivers_nothing_unless_the_space_opts_in() {
        let (none, _) = parse_profiles("");
        assert!(!none.for_role(ProfileRole::Interactive).deliver);
        let (default_only, _) = parse_profiles("[profile.default]\nbudget_tokens = 500\n");
        assert!(!default_only.for_role(ProfileRole::Interactive).deliver, "the default does not opt interactive in");
        assert!(default_only.for_role(ProfileRole::Worker).deliver);
        let (sections, _) = parse_agents(AGENTS);
        let profile = none.for_role(ProfileRole::Interactive);
        let slice = compile(&CompileInputs { sections: &sections, profile: &profile, role: ProfileRole::Interactive, tier: PacketTier::Tier3, owned_paths: &[], read_slice_available: true });
        assert_eq!(slice.text, "");
        assert_eq!(slice.tokens, 0);
        let opted = parse_profiles(PROFILES).0.for_role(ProfileRole::Interactive);
        assert!(opted.deliver);
    }

    #[test]
    fn profiles_inherit_the_default_and_carry_capabilities() {
        let (set, diagnostics) = parse_profiles(PROFILES);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let worker = set.for_role(ProfileRole::Worker);
        assert_eq!(worker.budget_tokens, Some(2000), "inherited from default");
        assert_eq!(worker.servers, Some(vec!["mast-agent".to_owned()]));
        assert_eq!(worker.settings_sources, Some(vec![SettingsSource::Project, SettingsSource::Local]));
        assert_eq!(worker.memory_index, Some(false));
        let caps = worker.capabilities.unwrap();
        assert!(caps.contains(&Capability::Mcp("mast-agent".into())));
        assert!(caps.contains(&Capability::Unknown("teleport".into())), "unknown names are carried, not rejected");
        assert_eq!(set.for_role(ProfileRole::Title).budget_tokens, Some(100));
        assert_eq!(set.for_role(ProfileRole::Lead).budget_tokens, Some(2000));
    }

    #[test]
    fn bad_toml_and_bad_values_degrade_with_diagnostics() {
        let (set, diagnostics) = parse_profiles("[profile.worker\n");
        assert!(set.is_empty());
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        let (set, diagnostics) = parse_profiles("[profile.worker]\nbudget_tokens = -4\nvariant = \"tiny\"\nmystery = 1\n[profile.wizard]\nbudget_tokens = 5\n");
        assert_eq!(set.for_role(ProfileRole::Worker).budget_tokens, None);
        assert_eq!(diagnostics.len(), 4, "{diagnostics:?}");
    }

    #[test]
    fn a_later_layer_overrides_a_same_titled_section() {
        let root = parse_agents("## Rules\nroot\n## Other\nkeep\n").0;
        let item = parse_agents("## rules\nitem\n").0;
        let merged = merge_sections(vec![root, item]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].text, "## rules\nitem");
    }

    #[test]
    fn diagnostics_carry_per_section_bytes() {
        let slice = compiled(ProfileRole::Worker, PacketTier::Tier1, &[], None, true);
        let rows = usage_diagnostics(&slice);
        assert!(rows.iter().all(|r| r.category == "context_profile" && r.method == "bytesOnly"));
        let rules = rows.iter().find(|r| r.id == "context_profile:space-rules").unwrap();
        assert_eq!((rules.stage.as_str(), rules.bytes), ("kept", 62));
        let map = rows.iter().find(|r| r.id == "context_profile:crate-map").unwrap();
        assert_eq!((map.stage.as_str(), map.bytes), ("dropped:otherTier", 0));
        assert_eq!(rows.last().unwrap().bytes, slice.text.len() as u64);
    }

    #[test]
    fn the_same_files_compile_to_the_same_text_every_time() {
        // Provider-agnostic by construction: compile has no harness input.
        let a = compiled(ProfileRole::Worker, PacketTier::Tier2, &["crates/core/x.rs"], None, true);
        let b = compiled(ProfileRole::Worker, PacketTier::Tier2, &["crates/core/x.rs"], None, true);
        assert_eq!(a, b);
    }

    #[test]
    fn agents_reads_reach_sections_the_slice_left_out() {
        let (sections, _) = parse_agents(AGENTS);
        let read = read_agents(&sections, Some("storage contracts")).unwrap();
        assert!(read.text.contains("Stored ids never change shape"));
        assert_eq!(read_agents(&sections, Some("git-habits")).unwrap().title, "Git Habits");
        assert!(read_agents(&sections, Some("git habits")).unwrap().text.contains("Rebase"), "the full variant is returned");
        let error = read_agents(&sections, Some("nope")).unwrap_err();
        assert!(error.contains("Crate Map") && error.contains("Review Rules"), "{error}");
        assert!(read_agents(&sections, None).unwrap().text.starts_with("Space Rules\n"));
        assert!(read_agents(&[], Some("x")).unwrap_err().contains("no .mast/AGENTS.md"));
        assert_eq!(
            crate::context_slice::SliceTarget::parse("agents:C# rules"),
            Ok(crate::context_slice::SliceTarget::Agents { heading: Some("C# rules".into()) })
        );
        assert_eq!(crate::context_slice::SliceTarget::parse("agents"), Ok(crate::context_slice::SliceTarget::Agents { heading: None }));
    }

    #[test]
    fn files_load_from_the_worktree_first_then_the_space_root() {
        let temp = tempfile::tempdir().unwrap();
        let (space, tree) = (temp.path().join("space"), temp.path().join("tree"));
        for root in [&space, &tree] {
            std::fs::create_dir_all(root.join(".mast")).unwrap();
        }
        std::fs::write(space.join(".mast/AGENTS.md"), "## From Space\nx\n").unwrap();
        std::fs::write(space.join(".mast/context.toml"), "[profile.default]\n").unwrap();
        std::fs::write(tree.join(".mast/AGENTS.md"), "## From Tree\nx\n").unwrap();
        let files = load_files(&[tree.clone(), space.clone()]);
        assert!(files.agents.unwrap().contains("From Tree"));
        assert!(files.profiles.is_some(), "context.toml falls back to the Space root");
        let none = load_files(&[temp.path().join("missing")]);
        assert!(none.agents.is_none() && none.profiles.is_none());
    }

    #[test]
    fn the_profile_heads_layer_three_ahead_of_memory_rules() {
        use crate::context_slice::{build_packet, MemoryRule, PacketInputs};
        let rules = [MemoryRule { id: "R-1".into(), scope_glob: "**".into(), rule: "be kind".into(), verified_by: None }];
        let slice = compiled(ProfileRole::Worker, PacketTier::Tier1, &[], None, true);
        let owned: Vec<String> = Vec::new();
        let build = |profile: Option<&str>| {
            build_packet(&PacketInputs {
                tier: PacketTier::Tier1,
                role_prompt: "role",
                tool_schemas: "",
                instructions: &[],
                contracts: "c",
                memory_rules: &rules,
                owned_paths: &owned,
                profile_slice: profile,
                task_slice: "t",
            })
            .unwrap()
        };
        let with = build(Some(&slice.text));
        let without = build(None);
        assert!(with.layers[2].starts_with("# Space Rules"));
        assert!(with.layers[2].ends_with("- R-1 [**]: be kind"));
        assert_eq!(without.layers[2], "- R-1 [**]: be kind", "no profile leaves layer 3 as it was");
        assert_eq!(with.layers[0], without.layers[0]);
        assert_eq!(with.prefix_hash(2), without.prefix_hash(2));
        assert!(with.estimated_tokens > without.estimated_tokens);
    }
}
