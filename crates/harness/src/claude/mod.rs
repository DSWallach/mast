//! Claude Code harness: spawns the installed `claude` CLI and speaks its
//! stream-json protocol directly — no adapter process in between. Resurrected
//! from the pre-ACP driver (see docs/internal/research/harness.md) and modernized
//! against CLI 2.1.228.
//!
//! - stdout JSONL frames are normalized into [`AgentEvent`]s (init dedupe,
//!   subagent tagging, typed tool decoding, error-code mapping).
//! - PERMISSIONS ride the stdio control channel: `--permission-prompt-tool
//!   stdio` (undocumented — absent from `claude --help`, but it is the same
//!   transport the Claude Agent SDK's `query()` drives, and was re-validated
//!   live against 2.1.228: `can_use_tool` control requests arrive and
//!   allow/deny responses are honored). The alternative channel — an MCP
//!   permission tool — needs a server process and was rejected. Tool calls
//!   auto-allow (zeron sessions run unattended, parity with the ACP
//!   harness's preferred-allow behavior); `AskUserQuestion` round-trips
//!   through [`RunControls::request_input`].
//! - DONE is the CLI's own `result` frame, eagerly: background work (a
//!   spawned subagent) never holds the turn. The CLI natively runs a second
//!   wake turn when a background task finishes — a fresh `init` (same
//!   session id, deduped) plus another `result` — and both are forwarded;
//!   the engine's parked-session resume path turns them into the
//!   done→Working→done wake.
//! - SUBAGENT frames arrive on the same stdout tagged with a top-level
//!   `parent_tool_use_id`; they are wrapped in [`AgentEvent::Subagent`] and
//!   NEVER folded into the parent feed (a background subagent interleaves
//!   with the parent's own stream — folding them in split contiguous text
//!   around phantom tool calls).
//! - Steering: queued [`SteerMessage`]s are written to stdin as user lines at
//!   any time; the CLI folds them into the running turn at its own step
//!   boundary.
//! - Interrupt: cancelling [`RunControls::interrupt`] sends the protocol-level
//!   interrupt control request, then escalates to SIGTERM and SIGKILL.

pub mod catalog;
mod discovery;
pub mod context_profile;
mod hooks;
mod instructions;
mod normalize;
mod wire;
mod usage;

pub use normalize::decode_tool_use;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, Model, ReasoningLevel, RunRequest, SlashCommand,
    UserInputAnswer, UserInputQuestion,
};

use crate::process::{ChildStdin, Command, GroupChild as Child, Stdio};
use crate::{
    Harness, HarnessError, InstructionSupport, RunControls, Signal, send_signal, shutdown_child,
};
use catalog::{apply_ultrathink, to_effort};
use normalize::Normalizer;
use wire::{ControlRequestFrame, Frame, allow_response, control_response_line};

/// The window a Claude session runs at when its chat chose none: the 200K
/// native window, with the CLI's own 1M default switched off. The CLI gives
/// Opus 5.5 and Sonnet 5.5 a 1M window unless told otherwise, and a 1M
/// session re-sends up to five times the context on every tool call.
pub const DEFAULT_CONTEXT_LIMIT_TOKENS: u64 = 200_000;

/// The token limit a Claude run is held to: the chat's `contextWindow`
/// choice, else [`DEFAULT_CONTEXT_LIMIT_TOKENS`]. "Default" and an absent
/// option both mean the default limit, never "whatever the CLI picks".
pub fn effective_context_limit(options: &serde_json::Map<String, serde_json::Value>) -> u64 {
    mast_proto::context_limit_tokens(options).unwrap_or(DEFAULT_CONTEXT_LIMIT_TOKENS)
}

/// Locate the device's installed Claude Code CLI: our own PATH, then the
/// login-shell PATH snapshot (the user's shell init shapes PATH in ways a
/// GUI/service launch never sees — see [`crate::shell_env`]), then known
/// install locations as a last resort. The `CLAUDE_CODE_EXECUTABLE` override
/// is applied by [`ClaudeHarness::resolve_executable`], so availability and
/// launches agree on one resolution order. Resolved per call — cheap after
/// the snapshot is cached.
fn resolve_claude_executable() -> Option<PathBuf> {
    let mut extra = Vec::new();
    if let Some(home) = crate::executable::home_dir() {
        extra.push(home.join(".claude").join("local").join("claude"));
        extra.push(home.join(".local").join("bin").join("claude"));
    }
    extra.push(PathBuf::from("/opt/homebrew/bin/claude"));
    extra.push(PathBuf::from("/usr/local/bin/claude"));
    crate::executable::find_on_paths("claude", extra)
}

fn option_is_on(options: &serde_json::Map<String, Value>, key: &str) -> bool {
    match options.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "on" || s == "true",
        _ => false,
    }
}

/// A ready-to-spawn `claude auth login` for a managed account: shares the
/// harness's executable resolution and child PATH, and `CLAUDE_CONFIG_DIR`
/// makes the CLI itself write the login (Keychain item keyed to that dir, or
/// file credentials) so Mast never copies tokens. The caller owns stdio and
/// cancellation.
pub fn login_command(config_dir: &std::path::Path) -> Result<Command, HarnessError> {
    let exe = ClaudeHarness::new().resolve_executable()?;
    let mut cmd = Command::new(&exe);
    crate::compose_child_path(&mut cmd, &exe);
    cmd.args(["auth", "login"]);
    crate::account_home::apply(&mut cmd, HarnessId::ClaudeCode, Some(config_dir));
    Ok(cmd)
}

/// The Claude Code harness. Construct with [`ClaudeHarness::new`]; tests point
/// it at a fake CLI with [`ClaudeHarness::with_executable`].
pub struct ClaudeHarness {
    executable: Option<PathBuf>,
    /// Mast-owned cwd for automatic catalog probes. Never a user project or HOME.
    model_discovery_cwd: Option<PathBuf>,
    /// Grace between the interrupt control request and SIGTERM.
    interrupt_grace: Duration,
    /// Grace between SIGTERM and SIGKILL.
    kill_grace: Duration,
    initialize: discovery::InitializeCache,
    models_cache: crate::catalog::Catalog,
    /// Slash commands, unlike models, depend on the cwd a probe runs in
    /// (project-scoped `.claude/commands` and skills) — kept separate from
    /// `initialize` for that reason; see [`discovery::CommandsCache`].
    commands_cache: discovery::CommandsCache,
    /// Mast-owned directory for Work Outline envelope files (see
    /// [`instructions`]); defaults beside the model-discovery directory.
    instruction_dir: Option<PathBuf>,
    /// `claude --help` instruction-flag probe, cached per executable identity.
    instruction_probe: crate::instruction_support::ProbeCache,
    /// Mast-owned directory for per-Run `--mcp-config` files (see
    /// [`crate::agent_tools`]); defaults beside the model-discovery directory.
    agent_tools_dir: Option<PathBuf>,
    /// Managed account home (`CLAUDE_CONFIG_DIR`); `None` = the Default login.
    account_home: Option<PathBuf>,
}

impl Default for ClaudeHarness {
    fn default() -> Self {
        Self {
            executable: None,
            model_discovery_cwd: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            initialize: discovery::InitializeCache::default(),
            models_cache: crate::catalog::Catalog::default(),
            commands_cache: discovery::CommandsCache::default(),
            instruction_dir: None,
            instruction_probe: Default::default(),
            agent_tools_dir: None,
            account_home: None,
        }
    }
}

impl ClaudeHarness {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a fixed CLI binary instead of PATH/known-location resolution.
    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// Run every spawn against this managed account home.
    pub fn with_account_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.account_home = Some(home.into());
        self
    }

    /// Point a spawn at this harness's account home (no-op for Default).
    fn apply_home(&self, cmd: &mut Command) {
        crate::account_home::apply(cmd, HarnessId::ClaudeCode, self.account_home.as_deref());
    }

    /// Run automatic model probes in this Mast-owned directory.
    pub fn with_model_discovery_cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.model_discovery_cwd = Some(path.into());
        self
    }

    /// Write Work Outline envelope files under this Mast-owned directory.
    pub fn with_instruction_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.instruction_dir = Some(path.into());
        self
    }

    /// Write per-Run agent-tools MCP config files under this Mast-owned
    /// directory.
    pub fn with_agent_tools_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.agent_tools_dir = Some(path.into());
        self
    }

    fn agent_tools_dir(&self) -> PathBuf {
        self.agent_tools_dir
            .clone()
            .unwrap_or_else(|| crate::agent_tools::default_dir(self.model_discovery_cwd.as_deref()))
    }

    /// `--mcp-config <file>` for a Run with agent tools, plus the file guard
    /// the Run holds until it ends. Never `--strict-mcp-config`: the user's
    /// own MCP servers keep loading beside Mast's.
    fn agent_tools_args(
        &self,
        tools: Option<&crate::AgentToolsInjection>,
    ) -> Result<
        (
            Vec<std::ffi::OsString>,
            Option<crate::agent_tools::McpConfigFile>,
        ),
        HarnessError,
    > {
        let Some(tools) = tools else {
            return Ok((Vec::new(), None));
        };
        let file = crate::agent_tools::write_claude_mcp_config(&self.agent_tools_dir(), tools)?;
        let args = vec!["--mcp-config".into(), file.path().as_os_str().to_owned()];
        Ok((args, Some(file)))
    }

    /// The directory holding the CLI's `.claude.json`: the account home,
    /// else `CLAUDE_CONFIG_DIR`, else the home directory.
    fn claude_config_dir(&self) -> Option<PathBuf> {
        self.account_home
            .clone()
            .or_else(|| {
                std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(crate::executable::home_dir)
    }

    /// Leave the user's own `mast mcp` servers out of a run that carries the
    /// injected Mast server (see [`crate::user_mast_servers`]), through
    /// `deniedMcpServers` in the run's own `--settings`.
    fn deny_user_mast_servers(
        &self,
        settings: &mut serde_json::Map<String, Value>,
        cwd: &str,
        injected: Option<&crate::AgentToolsInjection>,
    ) {
        let Some(tools) = injected.filter(|tools| !tools.keep_user_mast_servers) else {
            return;
        };
        let names = crate::user_mast_servers::read_claude_user_mast_servers(
            self.claude_config_dir().as_deref(),
            cwd,
            &tools.server_name,
        );
        if let Some(denied) = crate::user_mast_servers::claude_denied_servers(&names) {
            settings.insert("deniedMcpServers".into(), denied);
        }
    }

    fn instruction_dir(&self) -> PathBuf {
        self.instruction_dir
            .clone()
            .unwrap_or_else(|| instructions::default_dir(self.model_discovery_cwd.as_deref()))
    }

    /// The argv tail for an instruction-bearing run: the envelope file plus
    /// `--system-prompt-snapshot off`, on every spawn (fresh, resume, crash
    /// respawn). Empty for runs without instructions.
    fn instruction_args(
        &self,
        request: &RunRequest,
    ) -> Result<Vec<std::ffi::OsString>, HarnessError> {
        match &request.instructions {
            None => Ok(Vec::new()),
            Some(delivery) => {
                let file =
                    instructions::write_envelope_file(&self.instruction_dir(), &delivery.envelope)?;
                Ok(instructions::delivery_args(&file))
            }
        }
    }

    /// Tune the interrupt→SIGTERM→SIGKILL escalation timing.
    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    /// Resolve the executable using the same overrides and search as a run.
    pub fn resolve_executable(&self) -> Result<PathBuf, HarnessError> {
        if let Some(p) = &self.executable {
            return crate::executable::validate_native_override(p);
        }
        if let Some(p) = std::env::var_os("CLAUDE_CODE_EXECUTABLE")
            && !p.is_empty()
        {
            return crate::executable::validate_native_override(&PathBuf::from(p));
        }
        resolve_claude_executable().ok_or_else(|| {
            HarnessError::NotInstalled(
                "claude (searched PATH, the login shell's PATH, ~/.claude/local, \
                 ~/.local/bin, /opt/homebrew/bin, /usr/local/bin, and \
                 fnm/nvm/volta/pnpm/bun install dirs; set \
                 CLAUDE_CODE_EXECUTABLE to override)"
                    .into(),
            )
        })
    }

    /// Set [`BASH_CWD_ENV`] for a Rules-mode run, unless the user set it, and
    /// always for a read-only run: its Bash check probes the git config of
    /// the run's cwd, so a `cd` must not carry into a later `git log`.
    fn apply_bash_working_dir(cmd: &mut Command, request: &RunRequest) {
        let rules_mode = request.approval_rules && !request.auto_approve;
        let read_only = request.sandbox == mast_proto::SandboxLevel::ReadOnly;
        if read_only || bash_cwd_for_run(rules_mode, std::env::var_os(BASH_CWD_ENV).as_deref()).set {
            cmd.env(BASH_CWD_ENV, "1");
        }
    }

    fn build_command(
        &self,
        exe: &PathBuf,
        request: &RunRequest,
        instruction_args: Vec<std::ffi::OsString>,
        mut settings: serde_json::Map<String, Value>,
        precompact: Option<&hooks::PreCompact>,
    ) -> Command {
        let mut cmd = Command::new(exe);
        crate::compose_child_path(&mut cmd, exe);
        self.apply_home(&mut cmd);
        crate::export_scheduled_task(&mut cmd, crate::ScheduledEnv::of(request));
        for (name, value) in subagent_limit_env(|name| std::env::var_os(name)) {
            cmd.env(name, value);
        }
        Self::apply_bash_working_dir(&mut cmd, request);
        cmd.args([
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            // Required by the CLI alongside `-p --output-format stream-json`.
            "--verbose",
            "--include-partial-messages",
            // Newer Claude models emit no readable thinking text unless a
            // summary is asked for (raw reasoning stays provider-private).
            "--thinking-display",
            "summarized",
            // Route permission prompts to the stdio control channel so
            // `can_use_tool` (and AskUserQuestion in particular) reaches us.
            // Undocumented flag; validated live against 2.1.228.
            "--permission-prompt-tool",
            "stdio",
        ]);
        // Never leave the model to the CLI: an empty model resolves to
        // Mast's default so `~/.claude/settings.json` cannot pick it silently.
        let model = mast_proto::resolve_model(HarnessId::ClaudeCode, request.model.as_deref());
        if request.model.as_deref().is_none_or(|m| m.trim().is_empty()) {
            tracing::debug!(
                model = model.as_deref().unwrap_or_default(),
                "claude run had no model; filled in the Mast default"
            );
        }
        if let Some(model) = &model {
            // Never leave the window to the CLI either: with nothing set it
            // gives Opus 5.5 and Sonnet 5.5 a 1M window (live-verified against
            // 2.1.329), and a session only compacts at about 87% of that. No
            // choice, or "Default", is the 200K session; a larger window is
            // paid for only when a chat chose it.
            let limit = effective_context_limit(&request.model_options);
            // Haiku 5.5 has a native 1M window under its exact model ID.
            // Use the suffix for other models that request a long window.
            // The config file's `contextWindowSuffix` flag overrides that rule.
            let suffix_model = crate::model_config::capabilities(HarnessId::ClaudeCode, model)
                .and_then(|caps| caps.context_window_suffix)
                .unwrap_or(model.as_str() != catalog::HAIKU_5_5);
            let needs_suffix = suffix_model && limit > DEFAULT_CONTEXT_LIMIT_TOKENS;
            if limit <= DEFAULT_CONTEXT_LIMIT_TOKENS {
                // Some models get 1M from the CLI on their own, so a limit of
                // 200K or less has to switch it off rather than omit the suffix.
                cmd.env("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1");
            } else {
                // An inherited value must not veto an explicit larger window.
                cmd.env_remove("CLAUDE_CODE_DISABLE_1M_CONTEXT");
            }
            // The CLI keeps a natively 1M model at 1M whatever else is set;
            // its auto-compact window is what makes it stop at the limit.
            if limit < 1_000_000 {
                cmd.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", limit.to_string());
            } else {
                // An inherited value must not cut an explicit full window short.
                cmd.env_remove("CLAUDE_CODE_AUTO_COMPACT_WINDOW");
            }
            cmd.arg("--model");
            cmd.arg(if needs_suffix {
                format!("{model}[1m]")
            } else {
                model.clone()
            });
        }
        if let Some(effort) = to_effort(request.reasoning, model.as_deref()) {
            cmd.args(["--effort", effort]);
        }
        // A named subagent profile (`.claude/agents/<name>.md`) runs as the
        // session's main agent. [`check_agent_option`] refuses a bad name
        // before spawning; this never passes one through.
        if let Some(agent) = mast_proto::agent_option(&request.model_options)
            .filter(|agent| mast_proto::is_valid_agent_name(agent))
        {
            cmd.args(["--agent", agent]);
        }
        // `read-only` is enforced by the CLI and the harness together:
        // file-mutating tools are denied, every Bash call is forced through
        // `can_use_tool` (an `ask` rule) where only the read-only command
        // subset ([`crate::shell_commands::read_only_check`]) is allowed, and
        // auto-approve never selects bypass mode for it. `workspace-write` is
        // the CLI's default (file tools confined to the cwd by its own
        // prompts; Bash is not sandboxed); `danger-full-access` is unchanged.
        let read_only = request.sandbox == mast_proto::SandboxLevel::ReadOnly;
        if request.auto_approve && !read_only {
            cmd.args([
                "--permission-mode",
                "bypassPermissions",
                "--dangerously-skip-permissions",
            ]);
        } else {
            cmd.args(["--permission-mode", "default"]);
            // Lets a chat switched to Auto mid-run enter bypass mode over the
            // control channel; the CLI refuses that for a session started
            // without it. Read-only runs never bypass.
            if !read_only {
                cmd.arg("--allow-dangerously-skip-permissions");
            }
        }
        if read_only {
            cmd.args(["--disallowedTools", READ_ONLY_DISALLOWED_TOOLS]);
            // An allow rule in the user's own Claude settings must not let
            // Bash skip the harness's read-only check.
            if let Some(permissions) = settings
                .entry("permissions")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                && let Some(ask) = permissions
                    .entry("ask")
                    .or_insert_with(|| serde_json::json!([]))
                    .as_array_mut()
            {
                ask.push(Value::String("Bash".into()));
            }
        }
        if let Some(resume) = &request.resume {
            cmd.arg(format!("--resume={resume}"));
        } else if let Some(source) = &request.fork_from {
            // A new session id seeded with the source's history; the source
            // session is left untouched.
            cmd.arg(format!("--resume={source}"));
            cmd.arg("--fork-session");
        }
        cmd.args(instruction_args);
        if option_is_on(&request.model_options, "fastMode") {
            settings.insert("fastMode".into(), Value::Bool(true));
        }
        if option_is_on(&request.model_options, "thinking") {
            settings.insert("alwaysThinkingEnabled".into(), Value::Bool(true));
        }
        if request.reasoning == Some(ReasoningLevel::Ultracode) {
            settings.insert("ultracode".into(), Value::Bool(true));
        }
        if let Some(precompact) = precompact {
            precompact.apply(&mut cmd, &mut settings);
        }
        if !settings.is_empty() {
            cmd.arg("--settings");
            cmd.arg(Value::Object(settings).to_string());
        }
        if !request.cwd.is_empty() {
            cmd.current_dir(&request.cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    /// Share the complete initialize response for the MODEL catalog, which is
    /// cwd-independent — the probe runs in a Mast-owned discovery directory.
    /// No user message is written; the short-lived child is retired after
    /// initialize. Command discovery uses its own per-cwd probe/cache
    /// instead (see [`Self::discover_commands`]) since project-scoped
    /// commands/skills depend on the cwd the CLI is handed.
    async fn initialize(&self, force: bool) -> Result<Value, HarnessError> {
        self.initialize
            .get(
                force,
                || self.model_context().map(|c| c.unwrap().key()),
                || self.probe_initialize(None),
            )
            .await
    }

    /// Slash commands for a SPECIFIC chat cwd: the CLI's `initialize`
    /// handshake advertises project-scoped custom commands/skills discovered
    /// from the directory it's spawned in (`<cwd>/.claude` alongside the
    /// global `~/.claude`), so this must run in that chat's cwd rather than
    /// the engine's own — the earlier bug: this used to fall through to the
    /// cwd-independent `initialize()` above, which meant a chat's project
    /// skills only ever showed up if they happened to match whatever
    /// directory the engine process itself started in. Cached separately
    /// per (credentials, cwd) — see [`discovery::CommandsCache`] — so
    /// switching between chats in different repos/worktrees doesn't respawn
    /// the CLI on every popup open.
    async fn discover_commands(&self, cwd: &str) -> Result<Vec<SlashCommand>, HarnessError> {
        // The global command request has the same cwd-independent initialize
        // response as the model catalog. Share that single safe probe; only
        // project-scoped command requests need the per-cwd cache below.
        if cwd.is_empty() {
            return self
                .initialize(false)
                .await
                .map(|response| parse_initialize_commands(&response));
        }
        let context = self.model_context()?.unwrap().key();
        self.commands_cache
            .get_or_probe(context, cwd, || async {
                self.probe_initialize(Some(cwd))
                    .await
                    .map(|response| parse_initialize_commands(&response))
            })
            .await
    }

    /// `cwd`: `None` runs in a Mast-owned discovery directory (the model
    /// catalog's use, which doesn't need a specific project); `Some` spawns
    /// the CLI there instead, so its `initialize` response reflects
    /// THAT directory's project-scoped commands/skills (command discovery's
    /// use — see [`Self::discover_commands`]).
    async fn probe_initialize(&self, cwd: Option<&str>) -> Result<Value, HarnessError> {
        let exe = self.resolve_executable()?;
        let discovery_cwd;
        let cwd = match cwd.filter(|cwd| !cwd.is_empty()) {
            Some(cwd) => std::path::Path::new(cwd),
            None => {
                discovery_cwd =
                    crate::executable::model_discovery_cwd(self.model_discovery_cwd.as_deref())?;
                &discovery_cwd
            }
        };
        let mut cmd = Command::new(&exe);
        crate::compose_child_path(&mut cmd, &exe);
        self.apply_home(&mut cmd);
        cmd.args([
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            // Mandatory with --print + stream-json output; without it the
            // CLI exits immediately with a usage error.
            "--verbose",
        ]);
        cmd.current_dir(cwd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = crate::process::spawn(&mut cmd).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("claude child has no stdio".into()));
        };
        const PROBE_ID: &str = "mast-command-probe";
        let discovery = async {
            let request = serde_json::json!({
                "type": "control_request",
                "request_id": PROBE_ID,
                "request": { "subtype": "initialize" },
            });
            stdin
                .write_all(format!("{request}\n").as_bytes())
                .await
                .map_err(HarnessError::Io)?;
            stdin.flush().await.map_err(HarnessError::Io)?;
            let mut lines = BufReader::new(stdout).lines();
            while let Some(line) = lines.next_line().await.map_err(HarnessError::Io)? {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if frame.get("type").and_then(Value::as_str) != Some("control_response") {
                    continue;
                }
                let response = frame.get("response").cloned().unwrap_or(Value::Null);
                if response.get("request_id").and_then(Value::as_str) != Some(PROBE_ID) {
                    continue;
                }
                if response.get("subtype").and_then(Value::as_str) == Some("error") {
                    let msg = response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("initialize control request failed");
                    return Err(HarnessError::Protocol(msg.into()));
                }
                return Ok(response);
            }
            Err(HarnessError::Protocol(
                "claude exited before answering the initialize control request".into(),
            ))
        };
        let result = tokio::time::timeout(Duration::from_secs(10), discovery).await;
        shutdown_child(&mut child, self.kill_grace).await;
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol("Claude initialize timed out".into())),
        }
    }
}

/// `commands` out of an `initialize` control_response payload
/// (`response.response.commands`: name / description / argumentHint).
fn parse_initialize_commands(response: &Value) -> Vec<SlashCommand> {
    response
        .get("response")
        .and_then(|r| r.get("commands"))
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|c| {
            let name = c.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            Some(SlashCommand {
                name: name.to_owned(),
                description: c
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                input_hint: c
                    .get("argumentHint")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// Tools denied for a `read-only` run (one comma-separated argument).
const READ_ONLY_DISALLOWED_TOOLS: &str = "Edit,Write,MultiEdit,NotebookEdit,PowerShell";

#[async_trait]
impl Harness for ClaudeHarness {
    fn id(&self) -> HarnessId {
        HarnessId::ClaudeCode
    }
    fn display_name(&self) -> &str {
        "Claude Code"
    }
    fn capabilities(&self) -> crate::HarnessCapabilities {
        crate::capabilities(self.id())
    }
    fn supports_session_fork(&self) -> bool {
        true
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
            ReasoningLevel::XHigh,
            ReasoningLevel::Max,
        ]
    }
    fn installed(&self) -> bool {
        // The launch resolver, not bare discovery: a valid CLAUDE_CODE_EXECUTABLE
        // (or a test `executable`) must report installed, and an invalid one
        // must not — availability and launches share one resolution.
        self.resolve_executable().is_ok()
    }

    /// Credential and executable identity scopes both initialize and catalog caches.
    fn model_context(&self) -> Result<Option<crate::ModelContext>, HarnessError> {
        crate::model_context::context_in(
            self.id(),
            &self.resolve_executable()?,
            &[],
            self.account_home.as_deref(),
        )
        .map(Some)
    }
    fn scoped_to_account_home(&self, home: &std::path::Path) -> Option<Arc<dyn Harness>> {
        Some(Arc::new(Self {
            executable: self.executable.clone(),
            model_discovery_cwd: self.model_discovery_cwd.clone(),
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            instruction_dir: self.instruction_dir.clone(),
            agent_tools_dir: self.agent_tools_dir.clone(),
            account_home: Some(home.to_path_buf()),
            ..Self::default()
        }))
    }
    fn fallback_models(&self) -> Vec<Model> {
        catalog::configured_models(self.account_home.as_deref())
    }
    async fn model_catalog(&self, force: bool) -> Result<crate::ModelCatalog, HarnessError> {
        self.model_context()?.unwrap().log();
        self.models_cache
            .get_with_timeout(
                force,
                Duration::from_secs(35),
                || self.model_context().map(|c| c.unwrap().key()),
                || async {
                    let response = self.initialize(force).await?;
                    catalog::with_discovered_models(
                        catalog::configured_models(self.account_home.as_deref()),
                        &response,
                    )
                },
            )
            .await
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_executable()?;
        match self.model_catalog(false).await {
            Ok(catalog) => Ok(catalog.models),
            Err(error) => {
                tracing::warn!(%error, source = "static", "Claude model discovery failed");
                Ok(self.fallback_models())
            }
        }
    }

    /// Slash commands from the CLI's `initialize` control-request handshake —
    /// the same channel the Claude Agent SDK's `query()` opens. The response
    /// carries every command with description + argument hint and involves no
    /// model turn (verified live, 2.1.228: the control_response is the first
    /// stdout line, well before any API traffic). Run with `cwd` so
    /// project-scoped commands/skills for THAT chat's repo/worktree are
    /// advertised (see [`Self::discover_commands`]); cached per (credentials,
    /// cwd) for a few minutes.
    async fn commands(&self, cwd: &str) -> Result<Vec<SlashCommand>, HarnessError> {
        self.discover_commands(cwd).await
    }

    /// `Supported` only when this executable lists both delivery flags
    /// (probed from `claude --help`, cached per executable identity).
    fn instruction_support(&self) -> InstructionSupport {
        let exe = match self.resolve_executable() {
            Ok(exe) => exe,
            Err(err) => {
                return InstructionSupport::Unsupported {
                    reason: err.to_string(),
                    upgrade_hint: Some("Install Claude Code".into()),
                };
            }
        };
        self.instruction_probe.get(&exe, instructions::probe)
    }

    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if request.instructions.is_some() {
            crate::require_instruction_support(self.id(), &self.instruction_support(), &request)?;
        }
        self.run_with_mode(request, controls, false, None, None).await
    }

    async fn run_with_agent_tools(
        &self,
        request: RunRequest,
        controls: RunControls,
        tools: crate::AgentToolsInjection,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        if request.instructions.is_some() {
            crate::require_instruction_support(self.id(), &self.instruction_support(), &request)?;
        }
        self.run_with_mode(request, controls, false, None, Some(&tools))
            .await
    }

    async fn run_title(
        &self,
        mut request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        request.instructions = None;
        request.resume = None;
        request.fork_from = None;
        request.worktree = None;
        request.attachments.clear();
        request.model_options.clear();
        request.auto_approve = false;
        self.run_with_mode(request, controls, true, None, None).await
    }

    async fn run_oneshot(
        &self,
        mut request: RunRequest,
        system_prompt: &str,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        request.instructions = None;
        request.resume = None;
        request.fork_from = None;
        request.worktree = None;
        request.attachments.clear();
        request.model_options.clear();
        request.auto_approve = false;
        request.approval_rules = false;
        request.sandbox = mast_proto::SandboxLevel::ReadOnly;
        self.run_with_mode(request, controls, true, Some(system_prompt), None)
            .await
    }
}

/// Refuse a run whose `agent` option is not a plain agent name, rather than
/// run without the agent the user picked. Claude Code resolves the
/// definition itself.
fn check_agent_option(request: &RunRequest) -> Result<(), HarnessError> {
    crate::agent_definition::request_agent(HarnessId::ClaudeCode, request).map(|_| ())
}

/// The one place Claude's `--tools` is emitted: the shared launch policy
/// (`launch_policy::resolve`) translated to Claude's built-in names. The task
/// spec's `extra_tools` are Claude-native names appended to the list.
fn claude_tools_arg(
    profile: Option<&mast_proto::context_profile::ContextProfile>,
    policy: Option<&crate::agent_tools::LaunchToolPolicy>,
) -> Option<String> {
    let resolved = crate::launch_policy::resolve(profile, policy)?;
    let mut tools = context_profile::tools_for(&resolved.capabilities);
    for tool in &resolved.extra_tools {
        // Claude treats separators and the literal "default" specially.
        let valid = !tool.is_empty()
            && tool != "default"
            && tool.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid {
            tracing::warn!(tool = %tool, "ignoring extra_tools entry: only plain built-in tool names are supported");
        } else if !tools.contains(&tool.as_str()) {
            tools.push(tool);
        }
    }
    Some(tools.join(","))
}

fn apply_tool_mode(
    cmd: &mut Command,
    title_only: bool,
    system_prompt: Option<&str>,
    agent_tools: Option<&crate::AgentToolsInjection>,
    profile: Option<&mast_proto::context_profile::ContextProfile>,
) {
    if title_only {
        cmd.args([
            "--system-prompt",
            system_prompt.unwrap_or(crate::TITLE_INSTRUCTIONS),
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            "{\"mcpServers\":{}}",
            "--setting-sources",
            "",
        ]);
    } else if let Some(list) =
        claude_tools_arg(profile, agent_tools.and_then(|tools| tools.tool_policy.as_ref()))
    {
        cmd.arg("--tools").arg(list);
    }
}

fn worker_settings(
    profile: Option<&mast_proto::context_profile::ContextProfile>,
    worker_sources: Option<&[mast_proto::context_profile::SettingsSource]>,
) -> serde_json::Map<String, Value> {
    use mast_proto::context_profile::SettingsSource;

    let mut settings = serde_json::Map::new();
    if let Some(sources) = worker_sources {
        if !sources.contains(&SettingsSource::User) {
            settings.insert("attribution".into(), serde_json::json!({"commit": "", "pr": ""}));
        }
        if profile.and_then(|profile| profile.memory_index).is_none() {
            settings.insert("autoMemoryEnabled".into(), Value::Bool(false));
        }
    }
    settings
}

impl ClaudeHarness {
    async fn run_with_mode(
        &self,
        request: RunRequest,
        controls: RunControls,
        title_only: bool,
        system_prompt: Option<&str>,
        agent_tools: Option<&crate::AgentToolsInjection>,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let exe = self.resolve_executable()?;
        check_agent_option(&request)?;
        let mut extra_args = self.instruction_args(&request)?;
        let profile = controls.context_profile.as_ref().filter(|_| !title_only);
        let mcp_tools = crate::context_profile::injected_server(profile, agent_tools);
        let strict_profile = profile.filter(|profile| context_profile::restricts_mcp(profile));
        let (tool_args, mut mcp_config_file) =
            self.agent_tools_args(mcp_tools.filter(|_| strict_profile.is_none()))?;
        extra_args.extend(tool_args);
        let worker_sources = agent_tools
            .and_then(|tools| tools.claude_worker_setting_sources.as_deref())
            .filter(|_| !title_only)
            .map(|defaults| {
                profile
                    .and_then(|profile| profile.settings_sources.as_deref())
                    .unwrap_or(defaults)
            });
        let precompact = if !title_only && agent_tools.is_some_and(|tools| tools.autonomous_leaf) {
            hooks::PreCompact::prepare(
                &self.agent_tools_dir(),
                effective_context_limit(&request.model_options),
            )?
        } else {
            None
        };
        let mut settings = worker_settings(profile, worker_sources);
        if strict_profile.is_none() {
            self.deny_user_mast_servers(&mut settings, &request.cwd, mcp_tools);
        }
        let mut cmd = self.build_command(&exe, &request, extra_args, settings, precompact.as_ref());
        apply_tool_mode(&mut cmd, title_only, system_prompt, agent_tools, profile);
        crate::account_home::scrub_worker_env(
            &mut cmd,
            HarnessId::ClaudeCode,
            self.account_home.as_deref(),
            request.sandbox,
            agent_tools,
        );
        if let Some(profile) = profile {
            context_profile::apply(&mut cmd, profile);
        }
        if let Some(sources) = worker_sources {
            if profile.and_then(|profile| profile.settings_sources.as_ref()).is_none() {
                context_profile::apply_settings_sources(&mut cmd, sources);
            }
            if profile.and_then(|profile| profile.memory_index).is_none() {
                cmd.env_remove("CLAUDE_CODE_DISABLE_AUTO_MEMORY");
            }
        }
        if let Some(profile) = strict_profile {
            mcp_config_file = Some(context_profile::apply_mcp(
                &mut cmd, profile, mcp_tools, &self.agent_tools_dir(),
            )?);
        }
        let mut child = crate::process::spawn(&mut cmd).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(crate::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("claude child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("claude child has no stdout".into()))?;
        let stderr_tail = crate::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "mast_harness::claude", "stderr: {line}");
                    tail.push(&line);
                }
            });
        }

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<StdinMsg>();
        tokio::spawn(stdin_writer(stdin, stdin_rx));

        // The initial prompt as the first stdin user line (streaming-input
        // mode). Ultrathink rides every user message — steers included.
        // Staged image attachments are inlined as base64 image content blocks
        // ahead of the text (verified against the real CLI); their path refs
        // also ride the prompt text, so a skipped/unreadable file degrades to
        // the old-app behavior (the agent opens the path with its Read tool).
        let images = load_image_blocks(&request.attachments).await;
        let first = wire::user_message_line_with_images(
            &apply_ultrathink(request.reasoning, &request.prompt),
            &images,
        );
        let _ = stdin_tx.send(StdinMsg::Line(first));

        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        if let Some(sources) = worker_sources {
            use mast_proto::context_profile::SettingsSource;
            let user = if sources.contains(&SettingsSource::User) { "on" } else { "off" };
            let memory = if profile.and_then(|profile| profile.memory_index).unwrap_or(false) {
                "on"
            } else {
                "off"
            };
            let _ = event_tx.try_send(Ok(AgentEvent::UsageDiagnostic {
                diagnostic: mast_proto::token_usage::UsageDiagnostic {
                    id: format!("user={user},memory={memory}"),
                    category: "claude_launch_settings".into(),
                    label: format!("Claude worker user settings {user}, auto memory {memory}"),
                    stage: "submittedToHarness".into(),
                    method: "configuration".into(),
                    ..Default::default()
                },
            }));
        }
        let session = run_session(Session {
            resumed: request.resume.is_some() || request.fork_from.is_some(),
            title_only,
            rules_mode: request.approval_rules && !request.auto_approve,
            read_only: request.sandbox == mast_proto::SandboxLevel::ReadOnly,
            cwd: Some(request.cwd.clone()).filter(|cwd| !cwd.is_empty()),
            child,
            stdout_lines: BufReader::new(stdout).lines(),
            stdin_tx,
            event_tx,
            controls,
            reasoning: request.reasoning,
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            stderr_tail,
            context_limit: effective_context_limit(&request.model_options),
        });
        tokio::spawn(async move {
            session.await;
            // The agent-tools config file lives exactly as long as the Run.
            drop(mcp_config_file);
            drop(precompact);
        });

        Ok(futures::stream::unfold(event_rx, |mut rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        })
        .boxed())
    }
}

enum StdinMsg {
    Line(String),
    /// Close stdin (end of steering input): the CLI finishes the current turn
    /// and exits, which ends the run stream at stdout EOF.
    Close,
}

/// Anthropic's API caps inline images at 5MB of raw bytes; larger files stay
/// path refs only.
const MAX_INLINE_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// Media type for an inline image block — extension first, magic bytes as the
/// fallback (pasted screenshots may carry odd names). Only the API-supported
/// inline types map; anything else (svg/bmp/tiff/…) returns `None`.
fn image_media_type(path: &std::path::Path, bytes: &[u8]) -> Option<&'static str> {
    let by_ext = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    };
    by_ext.or(match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    })
}

/// Load `RunRequest::attachments` into inline image blocks, best-effort: an
/// unreadable, oversized, or unsupported file is skipped — its path ref still
/// rides the prompt text — never fatal to the run.
async fn load_image_blocks(paths: &[String]) -> Vec<wire::ImageBlock> {
    use base64::Engine as _;
    let mut blocks = Vec::new();
    for path in paths {
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(target: "mast_harness::claude", %path, error = %err, "attachment unreadable; path ref only");
                continue;
            }
        };
        if bytes.len() as u64 > MAX_INLINE_IMAGE_BYTES {
            tracing::debug!(target: "mast_harness::claude", %path, "attachment over inline cap; path ref only");
            continue;
        }
        let Some(media_type) = image_media_type(std::path::Path::new(path), &bytes) else {
            tracing::debug!(target: "mast_harness::claude", %path, "attachment not an inline-supported image; path ref only");
            continue;
        };
        blocks.push(wire::ImageBlock {
            media_type: media_type.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        });
    }
    blocks
}

/// Owns the child's stdin; a write failure (EPIPE after the child died) is
/// tolerated and logged.
async fn stdin_writer(mut stdin: ChildStdin, mut rx: mpsc::UnboundedReceiver<StdinMsg>) {
    while let Some(msg) = rx.recv().await {
        match msg {
            StdinMsg::Line(line) => {
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.flush().await
                };
                if let Err(e) = write.await {
                    tracing::debug!(target: "mast_harness::claude", "stdin write failed (tolerated): {e}");
                    return;
                }
            }
            StdinMsg::Close => {
                let _ = stdin.shutdown().await;
                return;
            }
        }
    }
}

struct Session {
    resumed: bool,
    title_only: bool,
    /// Rules mode: tool requests go to the engine instead of being allowed.
    rules_mode: bool,
    /// Read-only runs never switch to bypass mode.
    read_only: bool,
    /// The run's working directory, attached to Bash approvals so Space
    /// rules can scope them.
    cwd: Option<String>,
    child: Child,
    stdout_lines: tokio::io::Lines<BufReader<crate::process::ChildStdout>>,
    stdin_tx: mpsc::UnboundedSender<StdinMsg>,
    event_tx: mpsc::Sender<Result<AgentEvent, HarnessError>>,
    controls: RunControls,
    reasoning: Option<ReasoningLevel>,
    interrupt_grace: Duration,
    kill_grace: Duration,
    /// Rolling stderr tail for the crash message on an unexpected exit.
    stderr_tail: crate::StderrTail,
    /// The limit the run is held to, so the reported window never exceeds it.
    context_limit: u64,
}

/// The per-run event loop: one task multiplexing stdout frames, the steering
/// mailbox, the interrupt token, and consumer liveness.
async fn run_session(session: Session) {
    let Session {
        resumed,
        title_only,
        mut rules_mode,
        read_only,
        cwd,
        mut child,
        mut stdout_lines,
        stdin_tx,
        event_tx,
        controls,
        reasoning,
        interrupt_grace,
        kill_grace,
        stderr_tail,
        context_limit,
    } = session;
    let RunControls {
        request_input,
        mut steering,
        interrupt,
        approval,
        ..
    } = controls;
    let mut approval = approval;
    let request_input = Arc::new(request_input);

    let mut norm = Normalizer::new();
    norm.set_resumed(resumed);
    norm.set_context_limit(context_limit);
    let mut steering_open = true;
    let mut interrupted = false;
    let mut interrupt_sent = false;
    let mut mode_changes = 0u32;
    let mut any_done = false;
    let mut done_after_interrupt = false;
    let mut escalation: Option<tokio::task::JoinHandle<()>> = None;

    'main: loop {
        tokio::select! {
            line = stdout_lines.next_line() => match line {
                Ok(Some(line)) => {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let frame = match wire::parse_frame(line) {
                        Ok(frame) => frame,
                        Err(e) => {
                            tracing::debug!(target: "mast_harness::claude", "unparseable frame (skipped): {e}");
                            continue;
                        }
                    };
                    if let Frame::ControlRequest(req) = frame {
                        if title_only {
                            let line = control_response_line(&req.request_id, serde_json::json!({
                                "behavior": "deny", "message": "Tools are disabled for title generation"
                            }));
                            let _ = stdin_tx.send(StdinMsg::Line(line));
                        } else {
                            handle_control_request(req, &request_input, &stdin_tx, rules_mode, read_only, cwd.as_deref());
                        }
                        continue;
                    }
                    for ev in norm.normalize(frame, interrupted) {
                        let is_done = matches!(ev, AgentEvent::Done { .. });
                        if event_tx.send(Ok(ev)).await.is_err() {
                            break 'main; // consumer gone — reap below
                        }
                        if is_done {
                            any_done = true;
                            if interrupted {
                                done_after_interrupt = true;
                                break 'main;
                            }
                        }
                    }
                }
                Ok(None) => break 'main, // stdout EOF: the CLI exited
                Err(e) => {
                    let _ = event_tx.send(Err(HarnessError::Io(e))).await;
                    break 'main;
                }
            },

            steer = steering.recv(), if steering_open && !interrupted => match steer {
                Some(msg) => {
                    let line = wire::user_message_line(&apply_ultrathink(reasoning, &msg.prompt));
                    let _ = stdin_tx.send(StdinMsg::Line(line));
                    // The CLI consumes the queued line at its own step
                    // boundary; rotate the assistant message id so post-steer
                    // output folds into a fresh message.
                    let (prev, next) = norm.rotate_for_steer();
                    let ev = AgentEvent::Steered {
                        assistant_message_id: Some(prev),
                        next_assistant_message_id: Some(next),
                    };
                    if event_tx.send(Ok(ev)).await.is_err() {
                        break 'main;
                    }
                }
                None => {
                    // Mailbox closed: end the input so the run can finish
                    // after the current turn.
                    steering_open = false;
                    let _ = stdin_tx.send(StdinMsg::Close);
                }
            },

            changed = async { approval.as_mut().expect("guarded").changed().await }, if approval.is_some() => {
                if changed.is_err() {
                    approval = None;
                    continue;
                }
                let posture = *approval.as_ref().expect("checked").borrow();
                rules_mode = posture.rules && !posture.auto_approve;
                mode_changes += 1;
                let mode = if posture.auto_approve && !read_only { "bypassPermissions" } else { "default" };
                let _ = stdin_tx.send(StdinMsg::Line(wire::set_permission_mode_request_line(&format!("mode_{mode_changes}"), mode)));
            },

            _ = interrupt.cancelled(), if !interrupt_sent => {
                interrupt_sent = true;
                interrupted = true;
                let _ = stdin_tx.send(StdinMsg::Line(wire::interrupt_request_line("int_1")));
                // Escalate if the CLI doesn't wind down within the grace
                // periods: SIGTERM (kills bash trees, runs SessionEnd hooks),
                // then SIGKILL. Aborted once the child is reaped.
                if let Some(pid) = crate::process::signal_target(&child) {
                    escalation = Some(tokio::spawn(async move {
                        tokio::time::sleep(interrupt_grace).await;
                        send_signal(&pid, Signal::Term);
                        tokio::time::sleep(kill_grace).await;
                        send_signal(&pid, Signal::Kill);
                    }));
                }
            },

            _ = event_tx.closed() => break 'main,
        }
    }

    // Terminal bookkeeping: never end the stream without a Done unless the
    // consumer already hung up.
    if !event_tx.is_closed() {
        if let Some(error) = norm.take_pending_limit_error() {
            let _ = event_tx.send(Ok(error)).await;
        }
        if interrupted && !done_after_interrupt {
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Interrupted,
                    result: None,
                    error: None,
                    session_id: norm.session_id.clone(),
                }))
                .await;
        } else if !interrupted && !any_done {
            let status = child.try_wait().ok().flatten();
            let _ = event_tx
                .send(Ok(AgentEvent::Done {
                    status: DoneStatus::Errored,
                    result: None,
                    error: Some(crate::crash_message("claude", status, &stderr_tail)),
                    session_id: norm.session_id.clone(),
                }))
                .await;
        }
    }

    shutdown_child(&mut child, kill_grace).await;
    if let Some(handle) = escalation {
        handle.abort();
    }
}

type RequestInputFn = Box<
    dyn Fn(Vec<UserInputQuestion>) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;

/// Serve one `can_use_tool` control request. Every tool is auto-approved
/// (unattended parity — the CLI still blocks until SOME response arrives, so
/// every request must be answered); `AskUserQuestion` is intercepted —
/// surface the questions through the engine's input bridge (which owns the
/// `InputRequested`/`InputResolved` lifecycle), wait for the user's answers
/// (in a subtask so the frame loop keeps flowing), and hand them back keyed
/// by question text, as the tool expects. In a read-only run, Bash is
/// checked against the read-only command subset first: a command outside it
/// is denied with a message naming it, one inside it goes on as usual.
fn handle_control_request(
    req: ControlRequestFrame,
    request_input: &Arc<RequestInputFn>,
    stdin_tx: &mpsc::UnboundedSender<StdinMsg>,
    rules_mode: bool,
    read_only: bool,
    cwd: Option<&str>,
) {
    if req.request.subtype != "can_use_tool" {
        tracing::debug!(
            target: "mast_harness::claude",
            "unhandled control_request subtype: {}", req.request.subtype
        );
        return;
    }
    if read_only && req.request.tool_name == "Bash" {
        let request_input = Arc::clone(request_input);
        let stdin_tx = stdin_tx.clone();
        let cwd = cwd.map(str::to_owned);
        tokio::spawn(async move {
            let command = req.request.input.get("command").cloned().unwrap_or(Value::Null);
            let probe_dir = cwd.clone();
            // The git probe runs a process; keep it off the frame loop.
            let check = tokio::task::spawn_blocking(move || {
                crate::shell_commands::read_only_check(&command, &mut || {
                    probe_dir.as_deref().is_some_and(|dir| {
                        !crate::shell_commands::git_config_runs_programs(std::path::Path::new(dir), &[])
                    })
                })
            })
            .await
            .unwrap_or_else(|_| Err("The read-only sandbox could not check this command.".into()));
            match check {
                Err(message) => {
                    let response = serde_json::json!({ "behavior": "deny", "message": message });
                    let _ = stdin_tx.send(StdinMsg::Line(control_response_line(&req.request_id, response)));
                }
                Ok(()) => handle_control_request(req, &request_input, &stdin_tx, rules_mode, false, cwd.as_deref()),
            }
        });
        return;
    }
    if req.request.tool_name != "AskUserQuestion" && rules_mode {
        // The CLI only forwards calls its own settings didn't allow; the
        // engine answers from the user's Mast rules or asks.
        let question = tool_approval_question(&req.request.tool_name, &req.request.input, cwd);
        let request_input = Arc::clone(request_input);
        let stdin_tx = stdin_tx.clone();
        tokio::spawn(async move {
            let id = question.id.clone();
            let answers = (request_input)(vec![question]).await.unwrap_or_default();
            let allowed = answers
                .iter()
                .find(|a| a.question_id == id)
                .and_then(|a| a.labels.first())
                .is_some_and(|label| label.eq_ignore_ascii_case("yes"));
            let response = if allowed {
                allow_response(req.request.input)
            } else {
                serde_json::json!({ "behavior": "deny", "message": "The user's Mast permission rules don't allow this tool call." })
            };
            let _ = stdin_tx.send(StdinMsg::Line(control_response_line(&req.request_id, response)));
        });
        return;
    }
    if req.request.tool_name != "AskUserQuestion" {
        let line = control_response_line(&req.request_id, allow_response(req.request.input));
        let _ = stdin_tx.send(StdinMsg::Line(line));
        return;
    }
    let request_input = Arc::clone(request_input);
    let stdin_tx = stdin_tx.clone();
    tokio::spawn(async move {
        let request_id = req.request_id;
        let input = req.request.input;
        let questions = parse_questions(&input);
        // The engine's input bridge is the SOLE emitter of
        // `InputRequested`/`InputResolved`: it mints the request id, parks the
        // resolver for `respond_input`, and surfaces both events. Emitting our
        // own copy here (keyed by Claude's control-request id) folded a SECOND
        // input part into the doc whose id no resolver knew — the QuestionPanel
        // answered that unanswerable twin and the run never resumed.
        //
        // A dropped sender (caller went away) degrades to empty answers so the
        // agent is unblocked rather than wedged.
        let answers = (request_input)(questions.clone()).await.unwrap_or_default();
        let updated = updated_input_with_answers(&input, &questions, &answers);
        let line = control_response_line(&request_id, allow_response(updated));
        let _ = stdin_tx.send(StdinMsg::Line(line));
    });
}

/// A Yes/No prompt for one Claude tool call, carrying the call in the
/// provider-neutral form the engine's rules read.
fn tool_approval_question(tool: &str, input: &Value, cwd: Option<&str>) -> UserInputQuestion {
    let (permission, question) = if tool == "Bash" {
        let command = input.get("command").and_then(Value::as_str).unwrap_or_default();
        (
            (!command.is_empty()).then(|| mast_proto::PermissionRequest::Command {
                command: Value::String(command.to_owned()),
            }),
            format!("Claude wants to run `{command}`. Allow it?"),
        )
    } else if let Some((server, name)) = tool
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .filter(|(server, name)| !server.is_empty() && !name.is_empty())
    {
        (
            Some(mast_proto::PermissionRequest::McpTool {
                server: server.to_owned(),
                tool: name.to_owned(),
            }),
            format!("Claude wants to use the `{name}` tool from the {server} MCP server. Allow it?"),
        )
    } else {
        let mut detail = input.to_string();
        if detail.chars().count() > 300 {
            detail = detail.chars().take(300).collect::<String>() + "…";
        }
        // A bare tool rule like `Write` must never let the agent edit the
        // rules themselves, so anything naming the rules file always asks.
        let text = input.to_string();
        let touches_rules = text.contains(".mast") && text.contains("settings");
        (
            (!touches_rules).then(|| mast_proto::PermissionRequest::Tool { name: tool.to_owned() }),
            format!("Claude wants to use `{tool}` with {detail}. Allow it?"),
        )
    };
    let command_approval = (tool == "Bash")
        .then(|| input.get("command").and_then(Value::as_str))
        .flatten()
        .filter(|command| !command.is_empty())
        .map(|command| mast_proto::CommandApproval {
            command: Value::String(command.to_owned()),
            cwd: cwd.map(str::to_owned),
            reason: None,
            sandbox_permissions: None,
        });
    let approval_scope = if command_approval.is_some() {
        mast_proto::ApprovalScope::Visible
    } else {
        mast_proto::ApprovalScope::Summary
    };
    UserInputQuestion {
        permission,
        header: if command_approval.is_some() { "Approve command" } else { "Approve tool" }.into(),
        command_approval,
        approval_scope: Some(approval_scope),
        allow_custom: false,
        id: uuid::Uuid::new_v4().to_string(),
        question,
        options: vec!["Yes".into(), "No".into()],
        multi_select: false,
    }
}

/// Parse Claude's `AskUserQuestion` tool input into [`UserInputQuestion`]s
/// (tolerant of `header`/`title`, `question`/`prompt`, string or object
/// options — option descriptions are dropped, the wire type carries labels).
fn parse_questions(input: &Value) -> Vec<UserInputQuestion> {
    let raw = input.get("questions").and_then(Value::as_array);
    raw.map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|q| {
            let field =
                |keys: [&str; 2]| keys.iter().find_map(|k| q.get(*k).and_then(Value::as_str));
            UserInputQuestion { permission: None,
                command_approval: None,
                approval_scope: None,
                allow_custom: true,
                id: uuid::Uuid::new_v4().to_string(),
                header: field(["header", "title"]).unwrap_or("Question").into(),
                question: field(["question", "prompt"]).unwrap_or("").into(),
                multi_select: ["multiSelect", "multi_select"]
                    .iter()
                    .find_map(|k| q.get(*k).and_then(Value::as_bool))
                    .unwrap_or(false),
                options: q
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| a.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .map(|op| match op {
                        Value::String(s) => s.clone(),
                        other => other
                            .get("label")
                            .or_else(|| other.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Merge the user's answers back into the tool input, keyed by question text
/// (single-select ⇒ a string, multi-select ⇒ an array), as the tool expects.
fn updated_input_with_answers(
    input: &Value,
    questions: &[UserInputQuestion],
    answers: &[UserInputAnswer],
) -> Value {
    let mut updated = match input {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    let mut by_question = serde_json::Map::new();
    for q in questions {
        let labels: Vec<String> = answers
            .iter()
            .find(|a| a.question_id == q.id)
            .map(|a| a.labels.clone())
            .unwrap_or_default();
        let value = if q.multi_select {
            Value::Array(labels.into_iter().map(Value::String).collect())
        } else {
            Value::String(labels.into_iter().next().unwrap_or_default())
        };
        by_question.insert(q.question.clone(), value);
    }
    updated.insert("answers".into(), Value::Object(by_question));
    Value::Object(updated)
}

/// Whether Claude chats start every Bash call in the run's cwd. Set per run
/// for Rules-mode runs ([`bash_cwd_for_run`]), so a `cd` can't move a later
/// `git status` away from the directory whose git config was checked; a
/// value the user set is passed through instead.
/// Claude's Bash keeps `cd` between calls. With this set every call starts
/// in the run's cwd, which is where Mast's git defaults read the config.
pub const BASH_CWD_ENV: &str = "CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR";

/// What a Claude run does with [`BASH_CWD_ENV`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BashCwd {
    /// Mast sets it to `1` at spawn.
    pub set: bool,
    /// Every Bash call starts in the run's cwd, whoever set the variable.
    pub pinned: bool,
}

/// Mast sets the variable only for a Rules-mode run (the only mode where its
/// default allows apply) and never over a value the user set: `user` is the
/// value in Mast's own environment, which the run inherits.
pub fn bash_cwd_for_run(rules_mode: bool, user: Option<&std::ffi::OsStr>) -> BashCwd {
    match user {
        Some(value) => BashCwd {
            set: false,
            pinned: matches!(
                value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
        },
        None => BashCwd { set: rules_mode, pinned: rules_mode },
    }
}

/// Subagents a Claude run may hold at once, unless the engine's own
/// environment sets `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS`.
pub(crate) const MAX_CONCURRENT_SUBAGENTS: u32 = 2;
/// Subagents a Claude session may start in total, unless the engine's own
/// environment sets `CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION`.
pub(crate) const MAX_SUBAGENTS_PER_SESSION: u32 = 8;

/// The subagent caps passed to every Claude run. Subagents run on the parent's
/// model and window and re-read their own context on every call; on Nov 30 2026
/// they spent 1.10B tokens, 19 times the Nov 25 level, one worker 373M over 15 of
/// them (plan artifact f83291625e62efb0613c4ca8352ea0c9). A variable already set
/// in the engine's environment wins, so `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` /
/// `CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION` there override these defaults.
fn subagent_limit_env(
    inherited: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, String)> {
    [
        ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", MAX_CONCURRENT_SUBAGENTS),
        ("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", MAX_SUBAGENTS_PER_SESSION),
    ]
    .into_iter()
    .filter(|(name, _)| inherited(name).is_none())
    .map(|(name, limit)| (name, limit.to_string()))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORE: &str = "Bash,Read,Edit,Write,Grep,Glob,ToolSearch";

    #[test]
    fn bash_stays_in_the_run_cwd_only_for_rules_runs() {
        // Rules mode with no value of the user's: Mast sets it, and the run is pinned.
        assert_eq!(bash_cwd_for_run(true, None), BashCwd { set: true, pinned: true });
        // Ask and Auto: untouched, and not pinned.
        assert_eq!(bash_cwd_for_run(false, None), BashCwd { set: false, pinned: false });
        // A value the user set is never overridden; it pins only if it's on.
        let user = |v: &str| bash_cwd_for_run(true, Some(std::ffi::OsStr::new(v)));
        assert_eq!(user("1"), BashCwd { set: false, pinned: true });
        assert_eq!(user("TRUE"), BashCwd { set: false, pinned: true });
        assert_eq!(user("0"), BashCwd { set: false, pinned: false });
        assert_eq!(user(""), BashCwd { set: false, pinned: false });
        assert!(!bash_cwd_for_run(false, Some(std::ffi::OsStr::new("0"))).set);

        let harness = ClaudeHarness::default();
        // A read-only run always pins, whatever Mast's own environment says.
        let read_only = harness.build_command(&PathBuf::from("/bin/claude"), &sandbox_request("read-only", false), vec![], Default::default(), None);
        assert!(
            read_only.as_std().get_envs().any(|(k, v)| k == BASH_CWD_ENV && v == Some(std::ffi::OsStr::new("1"))),
            "read-only"
        );
        // The spawned command, when Mast's own environment doesn't set it.
        if std::env::var_os(BASH_CWD_ENV).is_some() {
            return;
        }
        let env = |rules: bool, auto: bool| {
            let mut request = plain_request();
            request.approval_rules = rules;
            request.auto_approve = auto;
            let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            cmd.as_std()
                .get_envs()
                .find(|(k, _)| *k == BASH_CWD_ENV)
                .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
        };
        assert_eq!(env(true, false), Some(Some("1".into())), "Rules");
        assert_eq!(env(false, false), None, "Ask");
        assert_eq!(env(true, true), None, "Auto");
        assert_eq!(env(false, true), None, "Auto");
    }

    #[test]
    fn every_run_caps_subagents_unless_the_engine_environment_does() {
        let none = |_: &str| None;
        assert_eq!(
            subagent_limit_env(none),
            [
                ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", "2".to_owned()),
                ("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", "8".to_owned()),
            ]
        );
        let concurrent_set = |name: &str| {
            (name == "CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS").then(|| std::ffi::OsString::from("4"))
        };
        assert_eq!(
            subagent_limit_env(concurrent_set),
            [("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION", "8".to_owned())]
        );
        let harness = ClaudeHarness::default();
        let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &plain_request(), vec![], Default::default(), None);
        let names: Vec<_> = cmd.as_std().get_envs().map(|(k, _)| k.to_string_lossy().into_owned()).collect();
        for (name, _) in subagent_limit_env(|name| std::env::var_os(name)) {
            assert!(names.iter().any(|n| n == name), "{name} not passed");
        }
    }
    use serde_json::json;

    #[test]
    fn tool_approval_questions_describe_the_call() {
        use mast_proto::PermissionRequest;
        let bash = tool_approval_question("Bash", &json!({"command":"git log -3"}), None);
        assert_eq!(bash.permission, Some(PermissionRequest::Command { command: json!("git log -3") }));
        assert_eq!(bash.header, "Approve command");
        assert_eq!(bash.approval_scope, Some(mast_proto::ApprovalScope::Visible));
        assert_eq!(bash.command_approval.map(|details| details.command), Some(json!("git log -3")));
        let empty_bash = tool_approval_question("Bash", &json!({}), None);
        assert_eq!(empty_bash.header, "Approve tool");
        assert!(empty_bash.command_approval.is_none());
        let blank_bash = tool_approval_question("Bash", &json!({"command":""}), None);
        assert_eq!(blank_bash.header, "Approve tool");
        assert!(blank_bash.command_approval.is_none());
        assert_eq!(blank_bash.approval_scope, Some(mast_proto::ApprovalScope::Summary));
        let write = tool_approval_question("Write", &json!({"file_path":"/x","command":"ls"}), None);
        assert_eq!(write.header, "Approve tool");
        assert!(write.command_approval.is_none());
        assert_eq!(write.approval_scope, Some(mast_proto::ApprovalScope::Summary));
        let mcp = tool_approval_question("mcp__claude_ai_Notion__notion-update-page", &json!({}), None);
        assert_eq!(
            mcp.permission,
            Some(PermissionRequest::McpTool { server: "claude_ai_Notion".into(), tool: "notion-update-page".into() })
        );
        let edit = tool_approval_question("Edit", &json!({"file_path":"/x"}), None);
        assert_eq!(edit.permission, Some(PermissionRequest::Tool { name: "Edit".into() }));
        let rules_file = tool_approval_question("Write", &json!({"file_path":"/Users/d/.mast/settings.json"}), None);
        assert_eq!(rules_file.permission, None);
        assert_eq!(tool_approval_question("Bash", &json!({}), None).permission, None);
        let scoped = tool_approval_question("Bash", &json!({"command":"git log -3"}), Some("/work/space"));
        assert_eq!(scoped.command_approval.and_then(|details| details.cwd).as_deref(), Some("/work/space"));
    }

    #[tokio::test]
    async fn read_only_runs_allow_the_read_only_shell_subset_and_refuse_the_rest() {
        let never_asked: Arc<RequestInputFn> = Arc::new(Box::new(|_questions: Vec<UserInputQuestion>| {
            panic!("a read-only check must not ask the user")
        }));
        let respond = |command: &str, rules_mode: bool, callback: Arc<RequestInputFn>| {
            let request: ControlRequestFrame = serde_json::from_value(json!({
                "request_id":"r1", "request":{"subtype":"can_use_tool", "tool_name":"Bash", "input":{"command":command}}
            })).unwrap();
            async move {
                let (tx, mut rx) = mpsc::unbounded_channel();
                handle_control_request(request, &callback, &tx, rules_mode, true, None);
                let StdinMsg::Line(line) = rx.recv().await.unwrap() else { panic!("expected response") };
                serde_json::from_str::<Value>(&line).unwrap()["response"]["response"].clone()
            }
        };
        for command in ["ls -la crates | head -5", "rg -n 'fn (a|b)' src 2>/dev/null | wc -l", "ps aux | grep cargo", "env"] {
            let response = respond(command, false, Arc::clone(&never_asked)).await;
            assert_eq!(response["behavior"], "allow", "{command}: {response}");
        }
        for command in ["git push origin main", "rm x", "ls > out", "cat x | python3 -c 'import sys'", "curl https://x", "git status"] {
            let response = respond(command, false, Arc::clone(&never_asked)).await;
            assert_eq!(response["behavior"], "deny", "{command}: {response}");
            let message = response["message"].as_str().unwrap();
            assert!(message.contains("read-only sandbox"), "{message}");
        }
        let refused = respond("git push origin main", false, Arc::clone(&never_asked)).await;
        assert!(refused["message"].as_str().unwrap().contains("`git push origin main`"), "{refused}");
        // In Rules mode a command that passes still goes to the engine.
        let asked: Arc<RequestInputFn> = Arc::new(Box::new(|questions: Vec<UserInputQuestion>| {
            assert_eq!(questions[0].permission, Some(mast_proto::PermissionRequest::Command { command: json!("ls") }));
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(vec![UserInputAnswer { question_id: questions[0].id.clone(), labels: vec!["No".into()] }]).unwrap();
            rx
        }));
        assert_eq!(respond("ls", true, asked).await["behavior"], "deny");
        // Other tools are untouched by the shell check.
        let request: ControlRequestFrame = serde_json::from_value(json!({
            "request_id":"r2", "request":{"subtype":"can_use_tool", "tool_name":"Read", "input":{"file_path":"/x"}}
        })).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        handle_control_request(request, &never_asked, &tx, false, true, None);
        let StdinMsg::Line(line) = rx.recv().await.unwrap() else { panic!("expected response") };
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["response"]["response"]["behavior"], "allow");
    }

    #[tokio::test]
    async fn rules_mode_routes_tool_calls_to_the_engine_and_denies_on_no() {
        for (label, behavior) in [("Yes", "allow"), ("No", "deny")] {
            let request: ControlRequestFrame = serde_json::from_value(json!({
                "request_id":"r1", "request":{"subtype":"can_use_tool", "tool_name":"Bash", "input":{"command":"git push"}}
            })).unwrap();
            let label = label.to_owned();
            let callback: Arc<RequestInputFn> = Arc::new(Box::new(move |questions: Vec<UserInputQuestion>| {
                assert!(questions[0].permission.is_some());
                let (tx, rx) = tokio::sync::oneshot::channel();
                tx.send(vec![UserInputAnswer { question_id: questions[0].id.clone(), labels: vec![label.clone()] }]).unwrap();
                rx
            }));
            let (tx, mut rx) = mpsc::unbounded_channel();
            handle_control_request(request, &callback, &tx, true, false, None);
            let StdinMsg::Line(line) = rx.recv().await.unwrap() else { panic!("expected response") };
            let response: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["response"]["response"]["behavior"], behavior);
        }
    }

    fn instruction_request(
        resume: Option<&str>,
        transition: mast_proto::InstructionTransition,
    ) -> RunRequest {
        let rendered = "<zeron_work_outline_instructions version=\"1\" hash=\"abc\">\n1. Be terse\n</zeron_work_outline_instructions>\n";
        let mut request: RunRequest = serde_json::from_value(json!({
            "prompt": "p", "model": null, "reasoning": null, "cwd": "",
            "sandbox": "workspace-write", "resume": resume
        }))
        .unwrap();
        request.instructions = Some(mast_proto::InstructionDelivery {
            envelope: mast_proto::InstructionEnvelope {
                revision_id: "rev-1".into(),
                revision_hash: "hash-1".into(),
                envelope_version: 1,
                envelope_sha256: mast_proto::envelope_sha256(rendered),
                rendered: rendered.into(),
            },
            transition,
        });
        request
    }

    fn argv(harness: &ClaudeHarness, request: &RunRequest) -> Vec<String> {
        let args = harness.instruction_args(request).unwrap();
        let cmd = harness.build_command(&PathBuf::from("/bin/claude"), request, args, Default::default(), None);
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn scheduled_runs_reach_the_claude_process_environment() {
        let harness = ClaudeHarness::default();
        let envs = |scheduled: Option<&str>, writes: Option<bool>| {
            let mut request = plain_request();
            request.scheduled_task = scheduled.map(Into::into);
            request.scheduled_notion_writes = writes;
            let mut cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            cmd.as_std_mut()
                .get_envs()
                .filter(|(k, _)| k.to_string_lossy().starts_with("MAST_SCHEDULED_"))
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let task = ("MAST_SCHEDULED_TASK".to_owned(), "Daily".to_owned());
        let flag = |v: &str| ("MAST_SCHEDULED_WRITE_TO_NOTION".to_owned(), v.to_owned());
        assert_eq!(envs(Some("Daily"), Some(false)), [task.clone(), flag("0")]);
        assert_eq!(envs(Some("Daily"), Some(true)), [task.clone(), flag("1")]);
        assert_eq!(envs(Some("Daily"), None), [task]);
        assert!(envs(None, Some(false)).is_empty());
    }

    #[test]
    fn model_config_file_drives_launch_id_effort_and_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::model_config::FILE_NAME);
        std::fs::write(
            &path,
            r#"{"format":"mast.models/v1","harnesses":{"claude-code":{"models":[
                {"id":"claude-file-model","label":"File",
                 "capabilities":{"xhighNative":true,"contextWindowSuffix":true}}]}}}"#,
        )
        .unwrap();
        crate::model_config::install(dir.path());
        let harness = ClaudeHarness::default();
        let args = |effort: ReasoningLevel, window: Option<&str>| {
            let mut request = plain_request();
            request.model = Some("claude-file-model".into());
            request.reasoning = Some(effort);
            if let Some(window) = window {
                request.model_options.insert("contextWindow".into(), window.into());
            }
            let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<String>>()
        };
        let with_file = args(ReasoningLevel::XHigh, Some("1m"));
        assert!(with_file.windows(2).any(|w| w == ["--model", "claude-file-model[1m]"]));
        assert!(with_file.windows(2).any(|w| w == ["--effort", "xhigh"]));
        // Without the file the id-based rules apply: no suffix flag, xhigh clamps.
        std::fs::remove_file(&path).unwrap();
        let without = args(ReasoningLevel::XHigh, None);
        assert!(without.windows(2).any(|w| w == ["--model", "claude-file-model"]));
        assert!(without.windows(2).any(|w| w == ["--effort", "max"]));
    }

    #[test]
    fn autonomous_precompact_preserves_model_suffix_and_existing_settings() {
        let root = tempfile::tempdir().unwrap();
        let harness = ClaudeHarness::default();
        let mut request = plain_request();
        request.model = Some("claude-opus-5-5".into());
        request.model_options = json!({"contextWindow": "250k", "fastMode": "on"})
            .as_object().unwrap().clone();
        let exe = PathBuf::from("/bin/claude");
        let interactive = harness.build_command(&exe, &request, vec![], Default::default(), None);
        let hook = hooks::PreCompact::prepare(root.path(), 250_000)
            .unwrap().unwrap();
        let worker = harness.build_command(&exe, &request, vec![], Default::default(), Some(&hook));

        let args = |cmd: &Command| {
            cmd.as_std().get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
        };
        let interactive_args = args(&interactive);
        let worker_args = args(&worker);
        assert_eq!(flag_value(&interactive_args, "--model"), Some("claude-opus-5-5[1m]"));
        assert_eq!(flag_value(&worker_args, "--model"), Some("claude-opus-5-5[1m]"));
        assert_eq!(flag_value(&interactive_args, "--autocompact"), None);
        assert_eq!(flag_value(&worker_args, "--autocompact"), Some("212500"));
        assert_eq!(flag_value(&interactive_args, "--settings"), Some(r#"{"fastMode":true}"#));
        assert_eq!(worker_args.iter().filter(|arg| *arg == "--settings").count(), 1);
        let settings: Value = serde_json::from_str(flag_value(&worker_args, "--settings").unwrap()).unwrap();
        assert_eq!(settings["fastMode"], true);
        assert_eq!(settings["hooks"]["PreCompact"][0]["matcher"], "auto");
        assert_eq!(settings["hooks"]["PreCompact"][0]["hooks"][0]["type"], "command");
        assert!(worker.as_std().get_envs().any(|(key, value)| {
            key == "CLAUDE_CODE_AUTO_COMPACT_WINDOW" && value.is_none()
        }));
        // Launch path at the default 200K window: the flag and hook still ride.
        let mut default_request = plain_request();
        default_request.model = Some("claude-opus-5-5".into());
        let default_hook = hooks::PreCompact::prepare(root.path(), effective_context_limit(&default_request.model_options))
            .unwrap().unwrap();
        let default_worker = harness.build_command(&exe, &default_request, vec![], Default::default(), Some(&default_hook));
        let default_args = args(&default_worker);
        assert_eq!(flag_value(&default_args, "--autocompact"), Some("170000"));
        assert!(flag_value(&default_args, "--settings").is_some_and(|s| s.contains("PreCompact")));
        // The window is never compared with the model's native one: the
        // default 200K worker and a full 1M window compact at 85% too.
        assert_eq!(hooks::PreCompact::prepare(root.path(), 200_000).unwrap().unwrap().tokens, 170_000);
        assert_eq!(hooks::PreCompact::prepare(root.path(), 1_000_000).unwrap().unwrap().tokens, 850_000);
        // Under the CLI's 100K minimum there is nothing to set.
        assert!(hooks::PreCompact::prepare(root.path(), 100_000).unwrap().is_none());
    }

    #[test]
    fn explicit_context_window_reaches_the_claude_command() {
        let harness = ClaudeHarness::default();
        let build = |choice: Option<&str>| {
            let mut request = plain_request();
            if let Some(choice) = choice {
                request.model_options.insert("contextWindow".into(), choice.into());
            }
            let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            let std = cmd.as_std();
            let disabled = std
                .get_envs()
                .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_1M_CONTEXT" && v.is_some());
            if choice == Some("1m") {
                assert!(std
                    .get_envs()
                    .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_1M_CONTEXT" && v.is_none()));
            }
            let args: Vec<String> = std.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            let model = args.iter().position(|a| a == "--model").map(|i| args[i + 1].clone());
            (disabled, model.is_some_and(|m| m.ends_with("[1m]")))
        };
        // No choice is the 200K session: the CLI's own 1M default is off.
        assert_eq!(build(None), (true, false));
        assert_eq!(build(Some("200k")), (true, false));
        assert_eq!(build(Some("1m")), (false, true));
        // "Default" is the same 200K session, never the CLI's pick.
        assert_eq!(build(Some("default")), (true, false));
        let request = {
            let mut request = plain_request();
            request
                .model_options
                .insert("contextWindow".into(), "default".into());
            request
        };
        let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(k, v)| k == "CLAUDE_CODE_DISABLE_1M_CONTEXT" && v.is_some_and(|v| v == "1"))
        );
    }

    #[test]
    fn a_chosen_limit_below_the_native_window_sets_the_compact_window() {
        let harness = ClaudeHarness::default();
        let build = |choice: Option<&str>| {
            let mut request = plain_request();
            if let Some(choice) = choice {
                request.model_options.insert("contextWindow".into(), choice.into());
            }
            let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            let std = cmd.as_std();
            let env = |name: &str| {
                std.get_envs()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
            };
            let args: Vec<String> =
                std.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            let suffixed = args
                .iter()
                .position(|a| a == "--model")
                .is_some_and(|i| args[i + 1].ends_with("[1m]"));
            (
                env("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
                env("CLAUDE_CODE_DISABLE_1M_CONTEXT"),
                suffixed,
            )
        };
        // No choice or "default": the 200K session, never the CLI's 1M default.
        // Both are set because 1M off alone is not a cap on every model.
        let default_window = (Some(Some("200000".into())), Some(Some("1".into())), false);
        assert_eq!(build(None), default_window);
        assert_eq!(build(Some("default")), default_window);
        assert_eq!(build(Some("")), default_window);
        // 250K and 500K need the long window and compact at the limit.
        assert_eq!(build(Some("250k")), (Some(Some("250000".into())), Some(None), true));
        assert_eq!(build(Some("500k")), (Some(Some("500000".into())), Some(None), true));
        assert_eq!(build(Some("750k")), (Some(Some("750000".into())), Some(None), true));
        assert_eq!(build(Some("300000")), (Some(Some("300000".into())), Some(None), true));
        // A hand-off's integer 250000 arrives as this string: the same 250K session.
        assert_eq!(build(Some("250000")), build(Some("250k")));
        // 1M is the full window: the suffix, and an inherited compact window removed.
        assert_eq!(build(Some("1m")), (Some(None), Some(None), true));
        // The retired 200K choice still holds: 1M off and compacting at 200K.
        assert_eq!(
            build(Some("200k")),
            (Some(Some("200000".into())), Some(Some("1".into())), false)
        );
    }

    #[test]
    fn a_natively_1m_model_is_held_by_its_compact_window() {
        let harness = ClaudeHarness::default();
        let build = |choice: Option<&str>| {
            let mut request = plain_request();
            request.model = Some(catalog::HAIKU_5_5.into());
            if let Some(choice) = choice {
                request.model_options.insert("contextWindow".into(), choice.into());
            }
            let cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            let std = cmd.as_std();
            let compact = std
                .get_envs()
                .find(|(k, _)| *k == "CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
            let args: Vec<String> = std.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            let model = args.iter().position(|a| a == "--model").map(|i| args[i + 1].clone());
            (compact, model)
        };
        // Haiku 5.5 is 1M under its exact id: no suffix ever, and the compact
        // window is what holds it, at the default without a choice.
        assert_eq!(build(None), (Some(Some("200000".into())), Some(catalog::HAIKU_5_5.into())));
        assert_eq!(build(Some("250k")), (Some(Some("250000".into())), Some(catalog::HAIKU_5_5.into())));
        assert_eq!(build(Some("1m")), (Some(None), Some(catalog::HAIKU_5_5.into())));
    }

    #[test]
    fn the_run_limit_defaults_to_200k() {
        let options = |value: Option<&str>| {
            let mut options = serde_json::Map::new();
            if let Some(value) = value {
                options.insert("contextWindow".into(), value.into());
            }
            options
        };
        assert_eq!(effective_context_limit(&options(None)), DEFAULT_CONTEXT_LIMIT_TOKENS);
        assert_eq!(effective_context_limit(&options(Some("default"))), DEFAULT_CONTEXT_LIMIT_TOKENS);
        assert_eq!(effective_context_limit(&options(Some("250k"))), 250_000);
        assert_eq!(effective_context_limit(&options(Some("1m"))), 1_000_000);
    }

    fn plain_request() -> RunRequest {
        serde_json::from_value(json!({
            "prompt": "p", "model": null, "reasoning": null, "cwd": "",
            "sandbox": "workspace-write", "resume": null
        }))
        .unwrap()
    }

    fn sandbox_request(sandbox: &str, auto_approve: bool) -> RunRequest {
        let mut request: RunRequest = serde_json::from_value(json!({
            "prompt": "p", "model": null, "reasoning": null, "cwd": "",
            "sandbox": sandbox, "resume": null
        }))
        .unwrap();
        request.auto_approve = auto_approve;
        request
    }

    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let i = args.iter().position(|a| a == flag)?;
        args.get(i + 1).map(String::as_str)
    }

    #[test]
    fn autonomous_tool_mode_only_adds_the_selected_builtin_tools() {

        let harness = ClaudeHarness::new();
        let request = plain_request();
        let args_for = |title_only, tools: Option<&crate::AgentToolsInjection>| {
            let mut cmd = harness.build_command(&PathBuf::from("/bin/claude"), &request, vec![], Default::default(), None);
            apply_tool_mode(&mut cmd, title_only, None, tools, None);
            cmd.as_std().get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
        };

        let mut tools = tools_injection();
        let baseline = args_for(false, None);
        assert_eq!(args_for(false, Some(&tools)), baseline);
        {
            tools.tool_policy = Some(crate::agent_tools::LaunchToolPolicy {
                extra_tools: vec!["Skill".into(), "ToolSearch".into()],
            });
            let args = args_for(false, Some(&tools));
            assert_eq!(args[..baseline.len()], baseline);
            assert_eq!(args[baseline.len()], "--tools");
            assert_eq!(args[baseline.len() + 1], format!("{CORE},Agent,Skill"));
            assert_eq!(args.len(), baseline.len() + 2);
        }

        let title_baseline = args_for(true, None);
        assert_eq!(args_for(true, Some(&tools)), title_baseline);
        assert_eq!(title_baseline[baseline.len() + 2], "--tools");
        assert_eq!(title_baseline[baseline.len() + 3], "");
    }

    #[test]
    fn explicit_profile_capabilities_beat_the_role_default_and_keep_extras() {
        use mast_proto::context_profile::{Capability, ContextProfile};

        let set = |extra: &[&str]| crate::agent_tools::LaunchToolPolicy {
            extra_tools: extra.iter().map(|tool| tool.to_string()).collect(),
        };
        let profile = ContextProfile {
            capabilities: Some(vec![Capability::Search, Capability::Subagents]),
            ..Default::default()
        };
        let no_agent = ContextProfile { capabilities: Some(vec![Capability::Search]), ..Default::default() };
        // No explicit profile: an autonomous worker keeps Agent. An explicit profile can drop it.
        assert_eq!(
            claude_tools_arg(None, Some(&set(&[]))).unwrap(),
            format!("{CORE},Agent")
        );
        assert_eq!(
            claude_tools_arg(Some(&no_agent), Some(&set(&[]))).unwrap(),
            "Read,Grep,Glob"
        );
        // The profile wins: no Bash/Edit/ToolSearch from the worker default; extras are appended.
        assert_eq!(
            claude_tools_arg(Some(&profile), Some(&set(&["WebSearch"]))).unwrap(),
            "Read,Grep,Glob,Agent,WebSearch"
        );
        // A profile without capabilities leaves the role default alone.
        assert_eq!(
            claude_tools_arg(Some(&ContextProfile::default()), Some(&set(&[]))).unwrap(),
            format!("{CORE},Agent")
        );
        // Profile alone, no engine tool set: the profile list is emitted.
        assert_eq!(claude_tools_arg(Some(&profile), None).unwrap(), "Read,Grep,Glob,Agent");
        assert!(claude_tools_arg(None, None).is_none());
    }

    #[test]
    fn extra_tools_drops_default_empty_and_non_builtin_names() {
        let list = |extra: &[&str]| {
            claude_tools_arg(None, Some(&crate::agent_tools::LaunchToolPolicy {
                extra_tools: extra.iter().map(|tool| tool.to_string()).collect(),
            }))
            .unwrap()
        };
        let core = CORE;
        assert_eq!(list(&["default", "", "mcp__a-b__c", "Bash(ls)", "WebSearch", "WebSearch"]), format!("{core},Agent,WebSearch"));
    }

    #[test]
    fn read_only_denies_mutating_tools_and_never_bypasses_permissions() {
        let harness = ClaudeHarness::new();
        for auto_approve in [false, true] {
            let args = argv(&harness, &sandbox_request("read-only", auto_approve));
            let denied = flag_value(&args, "--disallowedTools").expect("deny list");
            for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit", "PowerShell"] {
                assert!(denied.split(',').any(|t| t == tool), "{tool} in {denied}");
            }
            // Bash runs, but every call reaches the harness's read-only check.
            assert!(!denied.split(',').any(|t| t == "Bash"), "{denied}");
            let settings: Value = serde_json::from_str(flag_value(&args, "--settings").expect("settings")).unwrap();
            assert!(settings["permissions"]["ask"].as_array().unwrap().iter().any(|t| t == "Bash"), "{settings}");
            assert_eq!(flag_value(&args, "--permission-mode"), Some("default"));
            assert!(
                !args
                    .iter()
                    .any(|a| a.contains("bypass") || a.contains("skip-permissions"))
            );
        }
    }

    #[test]
    fn a_manager_run_denies_file_writing_and_checks_shell_tools_even_when_auto() {
        let harness = ClaudeHarness::new();
        for sandbox in ["workspace-write", "danger-full-access"] {
            let mut request = sandbox_request(sandbox, true);
            request.restrict_to_read_only();
            let args = argv(&harness, &request);
            let denied = flag_value(&args, "--disallowedTools").expect("deny list");
            for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit", "PowerShell"] {
                assert!(denied.split(',').any(|t| t == tool), "{sandbox}: {tool} in {denied}");
            }
            assert!(flag_value(&args, "--settings").is_some_and(|s| s.contains(r#""ask":["Bash"]"#)), "{args:?}");
            assert!(!args.iter().any(|a| a.contains("bypass") || a == "--dangerously-skip-permissions"));
        }
    }

    #[test]
    fn a_default_mode_run_can_still_be_switched_to_bypass_later() {
        let harness = ClaudeHarness::new();
        let args = argv(&harness, &sandbox_request("workspace-write", false));
        assert_eq!(flag_value(&args, "--permission-mode"), Some("default"));
        assert!(args.iter().any(|a| a == "--allow-dangerously-skip-permissions"), "{args:?}");
        let read_only = argv(&harness, &sandbox_request("read-only", false));
        assert!(!read_only.iter().any(|a| a.contains("skip-permissions")), "{read_only:?}");
    }

    #[test]
    fn writable_sandboxes_keep_their_existing_arguments() {
        let harness = ClaudeHarness::new();
        let ww = argv(&harness, &sandbox_request("workspace-write", false));
        assert!(!ww.iter().any(|a| a == "--disallowedTools"), "{ww:?}");
        assert_eq!(flag_value(&ww, "--permission-mode"), Some("default"));
        let danger = argv(&harness, &sandbox_request("danger-full-access", true));
        assert!(
            !danger.iter().any(|a| a == "--disallowedTools"),
            "{danger:?}"
        );
        assert_eq!(
            flag_value(&danger, "--permission-mode"),
            Some("bypassPermissions")
        );
    }

    #[test]
    fn fork_from_resumes_the_source_into_a_new_session() {
        let harness = ClaudeHarness::new();
        let mut request = plain_request();
        request.fork_from = Some("main-session".into());
        let args = argv(&harness, &request);
        assert!(args.iter().any(|a| a == "--resume=main-session"), "{args:?}");
        assert!(args.iter().any(|a| a == "--fork-session"), "{args:?}");
        // The side chat's own stored session wins once it has one.
        request.resume = Some("side-session".into());
        let args = argv(&harness, &request);
        assert!(args.iter().any(|a| a == "--resume=side-session"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--fork-session" || a == "--resume=main-session"));
        assert!(!argv(&harness, &plain_request()).iter().any(|a| a == "--fork-session"));
        assert!(harness.supports_session_fork());
    }

    fn model_arg(args: &[String]) -> Option<&str> {
        let i = args.iter().position(|a| a == "--model")?;
        args.get(i + 1).map(String::as_str)
    }

    #[test]
    fn a_missing_or_empty_model_resolves_to_the_mast_default() {
        let harness = ClaudeHarness::new();
        for model in [json!(null), json!(""), json!("  ")] {
            let mut request = plain_request();
            request.model = serde_json::from_value(model).unwrap();
            assert_eq!(
                model_arg(&argv(&harness, &request)),
                Some("claude-opus-5-5")
            );
        }
    }

    #[test]
    fn an_explicit_model_is_passed_through_unchanged() {
        let harness = ClaudeHarness::new();
        let mut request = plain_request();
        request.model = Some("claude-sonnet-5".into());
        assert_eq!(
            model_arg(&argv(&harness, &request)),
            Some("claude-sonnet-5")
        );
    }

    #[test]
    fn the_agent_option_runs_as_a_named_subagent() {
        let harness = ClaudeHarness::new();
        let plain = argv(&harness, &plain_request());
        assert!(!plain.iter().any(|a| a == "--agent"), "{plain:?}");
        assert!(check_agent_option(&plain_request()).is_ok());

        let mut request = plain_request();
        request.model = Some("claude-haiku-5-5".into());
        request
            .model_options
            .insert(mast_proto::AGENT_OPTION.into(), json!(" pr-review "));
        assert!(check_agent_option(&request).is_ok());
        let args = argv(&harness, &request);
        let at = args.iter().position(|a| a == "--agent").expect("--agent");
        assert_eq!(args[at + 1], "pr-review");
        assert_eq!(model_arg(&args), Some("claude-haiku-5-5"));

        for bad in ["--dangerously-skip-permissions", "a b", "x;rm"] {
            request
                .model_options
                .insert(mast_proto::AGENT_OPTION.into(), json!(bad));
            assert!(
                matches!(check_agent_option(&request), Err(HarnessError::Agent { .. })),
                "{bad}"
            );
            let args = argv(&harness, &request);
            assert!(!args.iter().any(|a| a == "--agent" || a == bad), "{args:?}");
        }
    }

    fn tools_injection() -> crate::AgentToolsInjection {
        crate::AgentToolsInjection {
            claude_worker_setting_sources: None,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(),
            command: PathBuf::from("/opt/mast/bin/mast"),
            args: vec!["mcp".into()],
            env: std::collections::BTreeMap::from([(
                "MAST_AGENT_TOKEN".into(),
                "secret-token".into(),
            )]),
        }
    }

    /// Agent tools ride `--mcp-config <Mast-owned file>` only when the
    /// engine injects them, never `--strict-mcp-config` (the user's own MCP
    /// servers keep loading), and the token never reaches argv.
    #[cfg(unix)]
    #[test]
    fn agent_tools_add_an_mcp_config_file_without_touching_user_config() {
        let dir = tempfile::tempdir().unwrap();
        let tools_dir = dir.path().join("agent-tools");
        let harness = ClaudeHarness::new().with_agent_tools_dir(&tools_dir);
        let request = plain_request();

        let without = argv(&harness, &request);
        assert!(
            !without.iter().any(|a| a.contains("mcp-config")),
            "{without:?}"
        );

        let (extra, file) = harness.agent_tools_args(Some(&tools_injection())).unwrap();
        let file = file.expect("a config file");
        let args: Vec<String> = harness
            .build_command(&PathBuf::from("/bin/claude"), &request, extra, Default::default(), None)
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--mcp-config").expect("flag");
        assert_eq!(args[at + 1], file.path().to_string_lossy());
        assert!(file.path().starts_with(&tools_dir));
        assert!(!args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
        assert!(!args.iter().any(|a| a.contains("secret-token")), "{args:?}");
        let body: Value =
            serde_json::from_str(&std::fs::read_to_string(file.path()).unwrap()).unwrap();
        assert_eq!(body["mcpServers"]["mast-agent"]["args"], json!(["mcp"]));
        assert_eq!(
            body["mcpServers"]["mast-agent"]["env"]["MAST_AGENT_TOKEN"],
            "secret-token"
        );
        assert!(harness.supports_agent_tools());
    }

    /// Every spawn path (fresh Run, native resume, crash respawn, explicit
    /// revision change) builds its argv here, so each must carry the
    /// envelope file AND `--system-prompt-snapshot off` (C3/C5/C8).
    #[cfg(unix)]
    #[test]
    fn every_instruction_bearing_spawn_carries_the_file_and_snapshot_off() {
        use mast_proto::InstructionTransition::{Continue, Fresh, Replace};
        let dir = tempfile::tempdir().unwrap();
        let harness = ClaudeHarness::new().with_instruction_dir(dir.path());
        for (resume, transition) in [
            (None, Fresh),
            (Some("sess-1"), Continue),
            (
                Some("sess-1"),
                Replace {
                    previous_revision_id: "rev-0".into(),
                },
            ),
        ] {
            let request = instruction_request(resume, transition.clone());
            let args = argv(&harness, &request);
            let file = args
                .iter()
                .position(|a| a == "--append-system-prompt-file")
                .and_then(|i| args.get(i + 1))
                .unwrap_or_else(|| panic!("no file flag for {transition:?}: {args:?}"));
            assert_eq!(
                std::fs::read_to_string(file).unwrap(),
                request.instructions.as_ref().unwrap().envelope.rendered
            );
            let snapshot = args.iter().position(|a| a == "--system-prompt-snapshot");
            assert_eq!(
                snapshot.and_then(|i| args.get(i + 1)).map(String::as_str),
                Some("off"),
                "{transition:?}: {args:?}"
            );
            assert_eq!(
                args.iter().any(|a| a.starts_with("--resume=")),
                resume.is_some()
            );
            // Never through the prompt or an inline system-prompt flag.
            assert!(
                !args
                    .iter()
                    .any(|a| a == "--append-system-prompt" || a == "--system-prompt")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn runs_without_instructions_keep_the_old_argv() {
        let harness = ClaudeHarness::new();
        let mut request =
            instruction_request(Some("sess-1"), mast_proto::InstructionTransition::Continue);
        request.instructions = None;
        let args = argv(&harness, &request);
        assert!(
            !args.iter().any(|a| a.contains("system-prompt")),
            "{args:?}"
        );
    }

    #[test]
    fn parses_questions_tolerantly() {
        let input = json!({
            "questions": [
                {
                    "header": "Choice",
                    "question": "Pick one",
                    "options": ["A", {"label": "B", "description": "second"}],
                    "multiSelect": false
                },
                { "title": "Alt", "prompt": "Pick many", "multi_select": true }
            ]
        });
        let qs = parse_questions(&input);
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].header, "Choice");
        assert_eq!(qs[0].options, vec!["A".to_string(), "B".to_string()]);
        assert!(!qs[0].multi_select);
        assert_eq!(qs[1].header, "Alt");
        assert_eq!(qs[1].question, "Pick many");
        assert!(qs[1].multi_select);
    }

    #[test]
    fn answers_key_by_question_text() {
        let input =
            json!({"questions": [{"header": "H", "question": "Pick one", "options": ["A", "B"]}]});
        let qs = parse_questions(&input);
        let answers = vec![UserInputAnswer {
            question_id: qs[0].id.clone(),
            labels: vec!["B".into()],
        }];
        let updated = updated_input_with_answers(&input, &qs, &answers);
        assert_eq!(updated["answers"]["Pick one"], json!("B"));
        // Original input is preserved alongside the answers.
        assert!(updated["questions"].is_array());
    }

    #[tokio::test]
    async fn multiple_question_control_response_preserves_answers() {
        let input = json!({"questions": [
            {"header":"One", "question":"Pick one?", "options":[{"label":"A"},{"label":"B"}], "multiSelect":false},
            {"header":"Many", "question":"Pick many?", "options":[{"label":"C"},{"label":"D"}], "multiSelect":true},
            {"header":"Other", "question":"Describe it?", "options":[{"label":"E"},{"label":"F"}], "multiSelect":false}
        ]});
        let request: ControlRequestFrame = serde_json::from_value(json!({
            "request_id":"request-1", "request":{"subtype":"can_use_tool", "tool_name":"AskUserQuestion", "input":input}
        })).unwrap();
        let callback: Arc<RequestInputFn> = Arc::new(Box::new(|questions| {
            let mut answers = vec![
                UserInputAnswer { question_id: questions[0].id.clone(), labels: vec!["B".into()] },
                UserInputAnswer { question_id: questions[1].id.clone(), labels: vec!["C".into(), "D".into()] },
                UserInputAnswer { question_id: questions[2].id.clone(), labels: vec!["custom response".into()] },
            ];
            mast_proto::validate_input_answers(&questions, &mut answers).unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(answers).unwrap();
            rx
        }));
        let (tx, mut rx) = mpsc::unbounded_channel();
        handle_control_request(request, &callback, &tx, false, false, None);
        let StdinMsg::Line(line) = rx.recv().await.unwrap() else { panic!("expected response") };
        let response: Value = serde_json::from_str(&line).unwrap();
        let mut expected_input = input;
        expected_input["answers"] = json!({"Pick one?":"B", "Pick many?":["C", "D"], "Describe it?":"custom response"});
        assert_eq!(response, json!({"type":"control_response", "response":{
            "subtype":"success", "request_id":"request-1", "response":{"behavior":"allow", "updatedInput":expected_input}
        }}));
    }
}
