//! User permission rules from `~/.mast/settings.json`, in Claude Code's
//! `permissions.{allow,deny,ask}` format. Harnesses describe a request as a
//! [`PermissionRequest`]; this module decides it. Anything it cannot read
//! exactly is `Ask`, never `Allow`.

use crate::EngineError;
use crate::approval_commands::{normalize_segment, parse_command};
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
    "Bash(gh run view:*)",
    "Bash(gh run list:*)",
    "Bash(aws * describe-*)",
    "Bash(aws * get-*)",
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
        self.decide_with(request, &|| false)
    }

    /// Decide a request that runs in `cwd`. The git defaults apply only when
    /// the effective git config there runs no program ([`git_config_runs_programs`]).
    pub fn decide_in(&self, request: &PermissionRequest, cwd: Option<&Path>) -> RuleDecision {
        self.decide_with(request, &|| cwd.is_some_and(|cwd| !git_config_runs_programs(cwd, &[])))
    }

    fn decide_with(&self, request: &PermissionRequest, git_safe: &dyn Fn() -> bool) -> RuleDecision {
        if self.error.is_some() {
            return RuleDecision::Ask;
        }
        let tool = match request {
            PermissionRequest::Command { .. } => Some("Bash"),
            PermissionRequest::Tool { name } => Some(name.as_str()),
            _ => None,
        };
        if tool.is_some_and(|t| self.guarded_tools.iter().any(|g| g == t)) {
            return RuleDecision::Ask;
        }
        match request {
            PermissionRequest::Command { command } => self.decide_command(command, git_safe),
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
        for (assignments, argv) in &words {
            if !assignments.is_empty() || hard_stop(argv) {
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
    // `Edit(src/**)`, `WebFetch(domain:x)` and other argument rules need the
    // provider's own matcher; only Claude's CLI can apply them.
    if text.contains('(') || text.is_empty() {
        return None;
    }
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        .then(|| Pattern::Tool(text.to_owned()))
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

/// Never answered by a rule, whatever the settings say: the rules file itself,
/// and privilege or recursive-delete commands.
fn hard_stop(argv: &[String]) -> bool {
    let program = Path::new(&argv[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    program == "sudo"
        || (program == "rm"
            && argv.iter().skip(1).any(|a| {
                a == "--recursive"
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains(['r', 'R']))
            }))
        || argv.iter().any(|a| touches_rules_file(a))
}

/// The rules file, however its path is spelled (`~/.mast/./settings.json`).
pub fn touches_rules_file(text: &str) -> bool {
    text.contains(".mast") && text.contains("settings")
}

/// Programs that run other programs: a prefix rule on them allows anything.
fn runs_other_programs(program: &str) -> bool {
    matches!(
        program,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "env"
            | "xargs"
            | "nohup"
            | "exec"
            | "eval"
            | "time"
            | "nice"
            | "timeout"
            | "watch"
            | "sudo"
            | "python"
            | "python3"
            | "node"
            | "ruby"
            | "perl"
            | "deno"
            | "bun"
            | "npx"
            | "osascript"
    )
}

/// The built-in read-only allow that covers one command segment, if any.
/// Checked only after the user's own deny, ask and allow rules and the hard
/// stops, so a deny or ask rule in the file always wins. The program must be
/// named bare (`ls`, never `./ls` or `/tmp/ls`), and options that make a
/// read-only program write files or run other programs keep it asking.
fn default_command_rule(argv: &[String]) -> Option<&'static str> {
    let program = argv.first()?.as_str();
    let args = &argv[1..];
    let has = |names: &[&str]| {
        args.iter().any(|a| {
            names
                .iter()
                .any(|n| a == n || a.strip_prefix(n).is_some_and(|rest| rest.starts_with('=')))
        })
    };
    match program {
        "ls" => Some("Bash(ls:*)"),
        "cat" => Some("Bash(cat:*)"),
        "head" => Some("Bash(head:*)"),
        "tail" => Some("Bash(tail:*)"),
        "wc" => Some("Bash(wc:*)"),
        "ps" => Some("Bash(ps:*)"),
        "grep" => Some("Bash(grep:*)"),
        // `--pre` runs a program on every file searched; `--hostname-bin`
        // runs one to get the host name for hyperlinks.
        "rg" => (!has(&["--pre", "--hostname-bin"])).then_some("Bash(rg:*)"),
        "find" => (!has(&[
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
        ]))
        .then_some("Bash(find:*)"),
        "sed" => sed_print_only(args).then_some("Bash(sed -n:*)"),
        "git" => {
            let sub = args.first()?.as_str();
            let rest = &args[1..];
            // `--output` writes a file and `--show-signature` runs
            // `gpg.program`. The repository's config can also make these
            // commands run programs (`core.fsmonitor`, `diff.external`, diff
            // drivers, `log.showSignature`): the caller checks it, see
            // [`git_config_runs_programs`].
            // A `%G` placeholder in `--format`/`--pretty` verifies signatures too.
            let writes = || has(&["--output", "--ext-diff", "--show-signature"]) || rest.iter().any(|a| a.contains("%G"));
            match sub {
                "status" => Some("Bash(git status:*)"),
                "log" if !writes() => Some("Bash(git log:*)"),
                "diff" if !writes() => Some("Bash(git diff:*)"),
                "show" if !writes() => Some("Bash(git show:*)"),
                "branch" if git_branch_lists_only(rest) => Some("Bash(git branch:*)"),
                _ => None,
            }
        }
        "gh" => {
            if !gh_stays_on_default_host(args.get(2..).unwrap_or_default()) {
                return None;
            }
            match (args.first()?.as_str(), args.get(1).map(String::as_str)) {
                // `--web` opens a browser.
                ("run", Some("view")) if !has(&["--web", "-w"]) => Some("Bash(gh run view:*)"),
                ("run", Some("list")) => Some("Bash(gh run list:*)"),
                _ => None,
            }
        }
        "aws" => aws_read_only(args),
        _ => None,
    }
}

/// Config keys that make `git status`, `log`, `diff`, `show` or `branch` run
/// a program: an fsmonitor hook, an external diff, a diff driver's command
/// or textconv filter, a clean or process filter driver, a pager (run when
/// the command has a terminal, as under Codex's PTY), and the signature
/// program (used by `log.showSignature`). A `submodule.*` key means
/// submodules, whose own config this probe never reads. In a partial clone
/// (`extensions.partialClone`, a promisor remote) `git show` or `diff` of a
/// missing object fetches it, which runs the remote's transport: an `ext::`
/// URL, `core.sshCommand` or `core.gitProxy`; `protocol.allow` keys are how
/// an `ext::` URL gets enabled. `format.pretty` and `pretty.<name>` can hold
/// a `%G` signature placeholder that `git log` and `show` then use.
/// `core.hooksPath` moves the hooks, one of which `git status` runs.
const GIT_PROGRAM_KEYS: &str = r"^(core\.fsmonitor|diff\.external|diff\..+\.(command|textconv)|filter\..+\.(clean|process)|core\.pager|pager\..+|gpg\.program|gpg\..+\.program|log\.showsignature|submodule\..+|extensions\.partialclone|remote\..+\.promisor|core\.sshcommand|core\.gitproxy|protocol\.allow|protocol\..+\.allow|format\.pretty|pretty\..+|core\.hookspath)$";

/// The filter settings `git lfs install` writes. They run git-lfs itself, so
/// they don't count; any other value under `filter.lfs` does.
const GIT_LFS_FILTERS: &[(&str, &str)] = &[
    ("filter.lfs.clean", "git-lfs clean -- %f"),
    ("filter.lfs.process", "git-lfs filter-process"),
];

/// Whether the effective git config in `cwd` (system, global, repository and
/// worktree, with includes) sets any key in [`GIT_PROGRAM_KEYS`], so a
/// read-only git command there could run a program. `core.fsmonitor` and
/// `log.showSignature` set to `false` don't count, nor do git-lfs's own
/// filters ([`GIT_LFS_FILTERS`]). A repository with
/// submodules (a `.gitmodules` file, or `submodule.*` keys) counts as yes:
/// `git status` recurses into them and reads their own config. A failure to
/// read the config counts as yes. So does an executable `post-index-change`
/// hook ([`git_index_hook_present`]). `env` is for tests.
pub fn git_config_runs_programs(cwd: &Path, env: &[(&str, &str)]) -> bool {
    // `.gitmodules` sits at the top of the work tree: look up to the first
    // directory holding `.git`.
    for dir in cwd.ancestors() {
        if dir.join(".gitmodules").exists() {
            return true;
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["config", "--get-regexp", GIT_PROGRAM_KEYS])
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return true;
    };
    let config_runs = match output.status.code() {
        // Exit 1: no key matched.
        Some(1) => false,
        Some(0) => String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            let off = matches!(key, "core.fsmonitor" | "log.showsignature")
                && matches!(value.trim().to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0");
            !off && !GIT_LFS_FILTERS.contains(&(key, value))
        }),
        _ => true,
    };
    config_runs || git_index_hook_present(cwd, env)
}

/// Whether the repository has an executable `post-index-change` hook, which
/// `git status` and `git diff` run when they refresh the index. `git rev-parse
/// --git-path` follows `core.hooksPath`. A failure to ask git counts as yes.
fn git_index_hook_present(cwd: &Path, env: &[(&str, &str)]) -> bool {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--git-path", "hooks/post-index-change"])
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let printed = String::from_utf8_lossy(&output.stdout);
    let printed = printed.trim_end_matches(['\n', '\r']);
    if printed.is_empty() {
        return true;
    }
    // The path is relative to `cwd` unless git printed it absolute.
    let hook = cwd.join(printed);
    let Ok(meta) = std::fs::metadata(&hook) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `-R`/`--repo` only in the bare `owner/repo` form: `host/owner/repo` or a
/// URL would send the request, and the user's token, to another host.
fn gh_stays_on_default_host(args: &[String]) -> bool {
    let part = |p: Option<&str>| {
        p.is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)))
    };
    let bare = |repo: &str| {
        let mut parts = repo.split('/');
        part(parts.next()) && part(parts.next()) && parts.next().is_none()
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = match arg.as_str() {
            "-R" | "--repo" => match iter.next() {
                Some(value) => value.as_str(),
                None => return false,
            },
            other => match other.strip_prefix("--repo=").or_else(|| other.strip_prefix("-R")) {
                Some(value) => value,
                None => continue,
            },
        };
        if !bare(value) {
            return false;
        }
    }
    true
}

/// `sed -n` with print-only scripts (`5p`, `10,20p`, `1,$p`, joined by `;`)
/// and file names: no `w`, `e` or in-place edits.
fn sed_print_only(args: &[String]) -> bool {
    let Some(("-n", rest)) = args.split_first().map(|(f, r)| (f.as_str(), r)) else {
        return false;
    };
    let Some((script, files)) = rest.split_first() else {
        return false;
    };
    let address = r"(\d+|\$)";
    let range = format!(r"{address}(,{address})?p");
    let re = regex::Regex::new(&format!(r"^{range}(;{range})*$")).expect("valid regex");
    re.is_match(script) && files.iter().all(|f| !f.starts_with('-'))
}

/// `git branch` that only lists: no names (which create a branch) and only
/// listing options. A `%(signature…)` atom in `--format` runs `gpg.program`.
fn git_branch_lists_only(args: &[String]) -> bool {
    if args.iter().any(|a| a.contains("%(signature")) {
        return false;
    }
    const FLAGS: &[&str] = &[
        "-a", "-r", "-l", "-v", "-vv", "--all", "--remotes", "--list", "--verbose", "--show-current",
        "--no-color", "--color",
    ];
    const VALUED: &[&str] = &["--sort=", "--format=", "--contains=", "--no-contains=", "--merged=", "--no-merged=", "--points-at="];
    args.iter()
        .all(|a| FLAGS.contains(&a.as_str()) || VALUED.iter().any(|p| a.starts_with(p)))
}

/// Operations that save their result to a positional output file. They are
/// left out by name, whatever their arguments look like.
const AWS_OUTFILE_OPERATIONS: &[&str] = &[
    "get-object",
    "get-object-torrent",
    "get-job-output",
    "get-media",
    "get-clip",
    "get-export",
    "get-sdk",
    "get-introspection-schema",
    "get-snapshot-block",
    "get-package-version-asset",
    "get-raw-message-content",
    "get-work-unit-results",
    "get-read-set",
    "get-reference",
    "get-chunk",
    "get-object-metadata",
    "get-images",
    "get-hls-streaming-session-url",
    "get-dash-streaming-session-url",
    "get-media-for-fragment-list",
];

/// `cd`, `pushd` and `popd` (also behind `builtin` or `command`) move the shell.
fn changes_directory(argv: &[String]) -> bool {
    let mut words = argv.iter().map(String::as_str);
    let mut program = words.next();
    while matches!(program, Some("builtin" | "command")) {
        program = words.next();
    }
    matches!(program, Some("cd" | "pushd" | "popd"))
}

/// Known operations that return a secret or a credential. Reading them would
/// put the secret in the chat, so they ask. The list isn't exhaustive.
const AWS_SECRET_OPERATIONS: &[(&str, &str)] = &[
    ("secretsmanager", "get-secret-value"),
    ("ssm", "get-parameter"),
    ("ssm", "get-parameters"),
    ("ssm", "get-parameters-by-path"),
    ("ecr", "get-login-password"),
    ("ecr-public", "get-login-password"),
    ("sts", "get-session-token"),
    ("sts", "get-federation-token"),
    ("codeartifact", "get-authorization-token"),
    ("eks", "get-token"),
    ("ssm", "get-parameter-history"),
    ("ecr", "get-authorization-token"),
    ("sso", "get-role-credentials"),
    ("redshift", "get-cluster-credentials"),
    ("redshift", "get-cluster-credentials-with-iam"),
    ("redshift-serverless", "get-credentials"),
    ("cognito-identity", "get-credentials-for-identity"),
    ("lightsail", "get-instance-access-details"),
    ("ec2", "get-password-data"),
    ("gamelift", "get-instance-access"),
];

/// Flags that take no value: the word after one is never its value. Any
/// `--no-…` flag counts too.
const AWS_VALUELESS_FLAGS: &[&str] = &[
    "--debug",
    "--dry-run",
    "--cli-auto-prompt",
];

/// `aws <service> describe-*` or `get-*`, with every later word an option or
/// an option's value. A bare word that isn't a value is an output file, so it
/// asks; a word after a value-less flag such as `--debug` or `--no-paginate`
/// is not a value. Operations that save a positional output file are left out
/// by name.
fn aws_read_only(args: &[String]) -> Option<&'static str> {
    let service = args.first()?;
    let op = args.get(1)?;
    if service.starts_with('-') {
        return None;
    }
    if AWS_OUTFILE_OPERATIONS.contains(&op.as_str())
        || AWS_SECRET_OPERATIONS.contains(&(service.as_str(), op.as_str()))
    {
        return None;
    }
    let mut previous_takes_value = false;
    for arg in &args[2..] {
        let option = arg.starts_with("--");
        if !option && !previous_takes_value {
            return None;
        }
        // `--outfile` writes a file; `--endpoint-url` sends the request (and
        // anything in it) to any host; `--ca-bundle` trusts any file as a CA.
        if ["--outfile", "--endpoint-url", "--ca-bundle"]
            .iter()
            .any(|flag| arg == flag || arg.strip_prefix(flag).is_some_and(|rest| rest.starts_with('=')))
        {
            return None;
        }
        let valueless = arg.starts_with("--no-") || AWS_VALUELESS_FLAGS.contains(&arg.as_str());
        previous_takes_value = option && !arg.contains('=') && !valueless;
    }
    if op.starts_with("describe-") {
        Some("Bash(aws * describe-*)")
    } else if op.starts_with("get-") {
        Some("Bash(aws * get-*)")
    } else {
        None
    }
}

/// Every Always allow option for a request: the narrow suggestion first and,
/// for an MCP tool, the whole server (`mcp__notion`) as well.
pub fn suggest_rules(request: &PermissionRequest) -> Vec<String> {
    let mut rules: Vec<String> = suggest_rule(request).into_iter().collect();
    if let PermissionRequest::McpTool { server, .. } = request
        && !server.contains("__")
    {
        rules.push(format!("mcp__{server}"));
    }
    rules
}

/// Suggest an allow rule for Always allow. Commands get the program plus its
/// first subcommand word; MCP tools get the exact tool.
pub fn suggest_rule(request: &PermissionRequest) -> Option<String> {
    match request {
        PermissionRequest::McpTool { server, tool } => Some(format!("mcp__{server}__{tool}")),
        PermissionRequest::Tool { name } => Some(name.clone()),
        // The joined name can't be split into server and tool safely.
        PermissionRequest::McpToolJoined { .. } => None,
        PermissionRequest::Command { command } => {
            let segments = parse_command(command)?;
            let [segment] = segments.as_slice() else {
                return None;
            };
            let (assignments, argv) = normalize_segment(segment)?;
            if !assignments.is_empty() || hard_stop(&argv) {
                return None;
            }
            let program = Path::new(&argv[0])
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if runs_other_programs(program) {
                return None;
            }
            // `git -C x status` would widen to all of git; offer just this command.
            if argv.get(1).is_some_and(|w| w.starts_with('-')) {
                return Some(format!("Bash({})", shell_words::join(&argv)));
            }
            let mut prefix = vec![argv[0].clone()];
            if let Some(sub) = argv.get(1).filter(|w| {
                !w.starts_with('-') && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            }) {
                prefix.push(sub.clone());
            }
            Some(format!("Bash({}:*)", shell_words::join(prefix)))
        }
    }
}

/// Validate a rule typed in the Always allow editor and say whether it covers
/// the request.
pub fn rule_covers(rule: &str, request: &PermissionRequest) -> Result<bool, String> {
    if parse_rule(rule).is_none() {
        return Err(
            "Mast can't check this kind of rule. Use Bash(...), mcp__server__tool or a tool name."
                .into(),
        );
    }
    let set = RuleSet {
        allow: vec![Rule {
            text: rule.to_owned(),
            pattern: parse_rule(rule).expect("checked above"),
        }],
        ..RuleSet::default()
    };
    Ok(matches!(set.decide(request), RuleDecision::Allow(_)))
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
    fn approval_rule_syntax_does_not_widen_allow_rules() {
        let rules = set(&["Bash(awk:*)", "Bash(find:*)", "Bash(echo:*)"], &[], &[]);
        let allow = |s: &str| matches!(rules.decide(&cmd(s)), RuleDecision::Allow(_));
        assert!(!allow("awk 'BEGIN{system(\"x\")}'"));
        assert!(!allow("find . -name '*.rs'"));
        assert!(!allow("echo x > /tmp/a.log 2>&1"));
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
        let request = PermissionRequest::Command {
            command: json!(["/opt/homebrew/bin/zsh", "-lc", "ls"]),
        };
        assert_eq!(suggest_rule(&request), None);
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
                "WebFetch(domain:x.com)",
                "WebSearch",
                "Bash()",
            ],
            &[],
            &[],
        );
        assert_eq!(
            rules.unsupported,
            ["Edit(src/**)", "WebFetch(domain:x.com)", "Bash()"]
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
            assert_eq!(rule_covers(&rule, &request), Ok(true), "{rule}");
        }
        assert_eq!(
            suggest_rule(&cmd("git log --oneline")).unwrap(),
            "Bash(git log:*)"
        );
        assert_eq!(suggest_rule(&cmd("git log | head")), None);
        assert_eq!(suggest_rule(&cmd("sudo ls")), None);
        assert!(rule_covers("Edit(x)", &cmd("ls")).is_err());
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
            "bash -c ls",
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
        // Without a default for `cd` it asks too.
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
        let status = std::process::Command::new("git")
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
            let status = std::process::Command::new("git")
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
            assert!(std::process::Command::new("git").arg("-C").arg(&nested).args(args).envs(env).output().unwrap().status.success());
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
        let rules = suggest_rules(&request);
        assert_eq!(rules, ["mcp__claude_ai_Notion__notion-fetch", "mcp__claude_ai_Notion"]);
        for rule in &rules {
            assert_eq!(rule_covers(rule, &request), Ok(true), "{rule}");
        }
        // The server rule covers the same server under another provider's name.
        assert_eq!(rule_covers("mcp__claude_ai_Notion", &mcp("notion", "notion-create-pages")), Ok(true));
        assert_eq!(suggest_rules(&cmd("git log --oneline")), ["Bash(git log:*)"]);
        assert!(suggest_rules(&cmd("python3 x.py")).is_empty());
    }
}
