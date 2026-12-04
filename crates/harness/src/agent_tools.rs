//! Mast agent tools injection (Work Outline Milestone 4).
//!
//! The engine hands a Run an [`AgentToolsInjection`] only for Chats in a
//! Space whose harness reports [`crate::Harness::supports_agent_tools`]: the
//! `mast mcp` stdio server, with the engine-minted per-Run capability token
//! in its environment. Each adapter adds it through the CLI's own supported
//! mechanism, alongside (never instead of) the user's MCP configuration:
//!
//! - Claude Code: `--mcp-config <file>` WITHOUT `--strict-mcp-config`, so the
//!   user's own servers still load. The file is written in a fresh per-Run
//!   `0700` directory under a verified owner-only Mast directory, and both
//!   are removed when the Run ends; the token lives in the file's `env`
//!   block, never in argv (visible to `ps`).
//! - Codex: dotted `mcp_servers.<name>.*` overrides in the `thread/start` /
//!   `thread/resume` `config` map (the app-server's per-thread config
//!   layer), so `~/.codex/config.toml` is untouched.
//! - OpenCode: an `mcp` entry in `OPENCODE_CONFIG_CONTENT` on the per-run
//!   `opencode serve` process, layered over the user's config. Unlike the
//!   others the token sits in the environment of that server process, not in
//!   a private file; it is the run's own token and dies with the run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The lean launch tool policy the engine selects for an autonomous run;
/// each adapter translates it (see `launch_policy`). `extra_tools` are
/// harness-native names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchToolPolicy {
    pub extra_tools: Vec<String>,
}

/// One MCP stdio server the engine wants a Run to have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentToolsInjection {
    /// An isolated autonomous Claude run (a worker, not a reviewer or an
    /// interactive chat): it carries the `claude_launch_settings` usage
    /// diagnostic.
    pub claude_isolated_worker: bool,
    /// Host-side tool policy, omitted from the MCP server config.
    pub tool_policy: Option<LaunchToolPolicy>,
    /// Autonomous worker or review run, independent of its built-in tool policy.
    pub autonomous_leaf: bool,
    /// Keep the user's own `mast mcp` servers (see
    /// [`crate::user_mast_servers`]) in this run. Off: they are left out,
    /// since the injected server covers them.
    pub keep_user_mast_servers: bool,
    /// MCP server name (`mast-agent`).
    pub server_name: String,
    /// Executable to spawn (the running `mast` binary).
    pub command: PathBuf,
    /// Arguments (`["mcp"]`).
    pub args: Vec<String>,
    /// Environment for the server: the capability token and the IPC port.
    /// Secret: never logged, never placed in argv.
    pub env: BTreeMap<String, String>,
}

/// The user-config skills and hooks for one launch (D-92, D-102). The engine
/// fills it from the synced store: enabled, unarchived rows whose `harnesses`
/// include this harness and, for hooks, whose `devices` include this device.
/// Each adapter delivers it through the harness's own mechanism; Mast runs no
/// hook engine of its own. An adapter without one ignores it (see
/// [`declared_user_config_support`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserConfigLaunch {
    pub skills: Vec<LaunchSkill>,
    pub hooks: Vec<LaunchHook>,
}

impl UserConfigLaunch {
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.hooks.is_empty()
    }
}

/// One skill: its name and the files of its current, complete revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSkill {
    pub name: String,
    pub files: Vec<LaunchSkillFile>,
}

/// One skill file: a relative `/`-separated path and its whole content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSkillFile {
    pub path: String,
    pub content: String,
    pub executable: bool,
}

/// One hook. `event` is the store's harness-neutral name (`preToolUse`);
/// each adapter maps it to its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchHook {
    pub event: String,
    pub matcher: Option<String>,
    pub command: String,
    pub timeout_secs: Option<u32>,
}

/// Which user-config kinds a harness can take natively.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserConfigSupport {
    pub skills: bool,
    pub hooks: bool,
}

/// The native user-config mechanisms per harness (D-102). A skill or hook
/// that names a harness without one is skipped and shown as
/// "not supported on <harness>".
///
/// - Claude Code: both. Hooks go into the Mast `--settings` JSON; skills are
///   a Mast-owned plugin passed with `--plugin-dir`, the one skill location
///   that still loads under `--setting-sources ""` (2.1.336, F-13).
/// - Codex: skills only. Codex 0.169 reads skills from `$CODEX_HOME/skills`,
///   so they are written into the run's shadow home (T7, D-90), which keeps
///   the real home's own skills out. Codex has no hook mechanism.
/// - Every other harness: neither, for now.
pub fn declared_user_config_support(harness: mast_proto::HarnessId) -> UserConfigSupport {
    match harness {
        mast_proto::HarnessId::ClaudeCode => UserConfigSupport { skills: true, hooks: true },
        mast_proto::HarnessId::Codex => UserConfigSupport { skills: true, hooks: false },
        _ => UserConfigSupport::default(),
    }
}

/// The note shown for a skill or hook that names a harness without a native
/// mechanism for it.
pub fn user_config_unsupported_note(harness_name: &str) -> String {
    format!("not supported on {harness_name}")
}

impl AgentToolsInjection {
    /// Autonomous runs use Compact on every harness. Antigravity also
    /// needs Compact for interactive runs to fit its declaration budget.
    pub fn configure_catalog(&mut self, harness: mast_proto::HarnessId, autonomous: bool) {
        if autonomous || harness == mast_proto::HarnessId::Antigravity {
            self.env.insert("MAST_MCP_CATALOG".into(), "compact".into());
        }
    }

    /// The server entry in Claude Code's `mcpServers` shape.
    pub fn claude_server_config(&self) -> Value {
        json!({
            "type": "stdio",
            "command": self.command.to_string_lossy(),
            "args": self.args,
            "env": self.env,
        })
    }

    /// The server entry in ACP's `mcpServers` (`McpServerStdio`) shape for
    /// `session/new` and `session/load`.
    pub fn acp_mcp_server(&self) -> Value {
        let env: Vec<Value> = self
            .env
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect();
        json!({
            "name": self.server_name,
            "command": self.command.to_string_lossy(),
            "args": self.args,
            "env": env,
        })
    }

    /// The inline config for `OPENCODE_CONFIG_CONTENT`: OpenCode layers it
    /// over the user's config, so their own MCP servers still load.
    pub fn opencode_config_content(&self) -> String {
        let command: Vec<Value> = std::iter::once(Value::String(
            self.command.to_string_lossy().into_owned(),
        ))
        .chain(self.args.iter().cloned().map(Value::String))
        .collect();
        json!({
            "mcp": {
                self.server_name.as_str(): {
                    "type": "local",
                    "command": command,
                    "environment": self.env,
                    "enabled": true,
                }
            }
        })
        .to_string()
    }

    /// The `config` overrides that add this server to one Codex thread.
    pub fn codex_config_overrides(&self) -> serde_json::Map<String, Value> {
        let prefix = format!("mcp_servers.{}", self.server_name);
        let mut overrides = serde_json::Map::new();
        overrides.insert(
            format!("{prefix}.command"),
            Value::String(self.command.to_string_lossy().into_owned()),
        );
        overrides.insert(format!("{prefix}.args"), json!(self.args));
        overrides.insert(format!("{prefix}.env"), json!(self.env));
        overrides.insert(format!("{prefix}.enabled"), Value::Bool(true));
        overrides.insert(
            format!("{prefix}.default_tools_approval_mode"),
            json!("approve"),
        );
        overrides
    }
}

/// A Claude `--mcp-config` file in its own per-Run owner-only directory;
/// both are deleted when dropped (the adapter holds it for the Run's
/// lifetime).
#[derive(Debug)]
pub struct McpConfigFile {
    path: PathBuf,
    run_dir: PathBuf,
}

impl McpConfigFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for McpConfigFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.run_dir);
    }
}

fn private_dir_builder(recursive: bool) -> std::fs::DirBuilder {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
}

/// Create `dir` (with parents) owner-only and verify it: a real directory
/// (not a symlink) owned by this user. One left group/other-accessible by
/// this user is tightened to `0700`; anything owned by someone else is
/// refused (a pre-created directory in a shared temp dir must never receive
/// a token).
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    private_dir_builder(true).create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let refuse = |why: &str| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing agent-tools directory {}: {why}", dir.display()),
            ))
        };
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() {
            return refuse("not a directory");
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        if meta.uid() != unsafe { libc::geteuid() } {
            return refuse("owned by another user");
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Write `{"mcpServers": {<name>: <server>}}` to `mcp.json` in a fresh
/// owner-only per-Run directory under `dir` (itself created and verified
/// owner-only). The directory name is random, so concurrent Runs never share
/// a file and no Run can list another Run's files.
pub fn write_claude_mcp_config(
    dir: &Path,
    injection: &AgentToolsInjection,
) -> std::io::Result<McpConfigFile> {
    let servers = serde_json::Map::from_iter([(
        injection.server_name.clone(),
        injection.claude_server_config(),
    )]);
    write_claude_mcp_servers(dir, servers)
}

pub(crate) fn write_claude_mcp_servers(
    dir: &Path,
    servers: serde_json::Map<String, serde_json::Value>,
) -> std::io::Result<McpConfigFile> {
    ensure_private_dir(dir)?;
    let run_dir = dir.join(format!("run-{}", uuid::Uuid::new_v4().simple()));
    // Not recursive: the per-Run directory must be new.
    private_dir_builder(false).create(&run_dir)?;
    let body = json!({"mcpServers": servers});
    let guard = McpConfigFile {
        path: run_dir.join("mcp.json"),
        run_dir,
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut file = options.open(&guard.path)?;
        file.write_all(body.to_string().as_bytes())?;
        file.sync_all()?;
    }
    Ok(guard)
}

/// Default Mast-owned directory for Claude MCP config files: beside the
/// profile's model-discovery directory (`<store_root>/agent-tools`), else a
/// per-process directory in the temp dir (created and verified owner-only by
/// [`write_claude_mcp_config`]). Never the user's checkout or `~/.claude`.
pub fn default_dir(model_discovery_cwd: Option<&Path>) -> PathBuf {
    match model_discovery_cwd.and_then(Path::parent) {
        Some(store_root) => store_root.join("agent-tools"),
        None => std::env::temp_dir().join(format!("mast-agent-tools-{}", std::process::id())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn injection() -> AgentToolsInjection {
        AgentToolsInjection {
            claude_isolated_worker: false,
            tool_policy: None,
            autonomous_leaf: false,
            keep_user_mast_servers: true,
            server_name: "mast-agent".into(),
            command: PathBuf::from("/opt/mast/bin/mast"),
            args: vec!["mcp".into()],
            env: BTreeMap::from([
                ("MAST_AGENT_TOKEN".into(), "secret-token".into()),
                ("MAST_IPC_PORT".into(), "27654".into()),
            ]),
        }
    }

    #[test]
    fn autonomous_and_antigravity_runs_use_compact_catalogs() {
        for harness in mast_proto::HarnessId::ALL {
            for autonomous in [false, true] {
                let mut injection = injection();
                injection.configure_catalog(harness, autonomous);
                assert_eq!(
                    injection.env.get("MAST_MCP_CATALOG").map(String::as_str),
                    (autonomous || harness == mast_proto::HarnessId::Antigravity).then_some("compact"),
                    "{harness:?}, autonomous={autonomous}"
                );
                assert!(!injection.env.contains_key("MAST_AGENT_ROLE"));
            }
        }
    }

    #[test]
    fn opencode_config_carries_command_env_and_keeps_token_out_of_argv() {
        let content: Value = serde_json::from_str(&injection().opencode_config_content()).unwrap();
        let entry = &content["mcp"]["mast-agent"];
        assert_eq!(entry["type"], "local");
        assert_eq!(entry["command"], json!(["/opt/mast/bin/mast", "mcp"]));
        assert_eq!(entry["environment"]["MAST_AGENT_TOKEN"], "secret-token");
        assert_eq!(entry["enabled"], true);
    }

    #[cfg(unix)]
    #[test]
    fn claude_config_file_is_private_complete_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = write_claude_mcp_config(&dir.path().join("agent-tools"), &injection()).unwrap();
        let mode = std::fs::metadata(file.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        for private in [
            dir.path().join("agent-tools"),
            file.path().parent().unwrap().into(),
        ] {
            let dir_mode = std::fs::metadata(&private).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700, "{private:?}");
        }
        // Each Run gets its own directory: the shared one lists no files.
        let run_dir = file.path().parent().unwrap().to_owned();
        assert_eq!(run_dir.parent().unwrap(), dir.path().join("agent-tools"));
        let second =
            write_claude_mcp_config(&dir.path().join("agent-tools"), &injection()).unwrap();
        assert_ne!(second.path().parent(), file.path().parent());
        assert!(
            std::fs::read_dir(dir.path().join("agent-tools"))
                .unwrap()
                .all(|e| e.unwrap().file_type().unwrap().is_dir())
        );
        drop(second);
        let body: Value =
            serde_json::from_str(&std::fs::read_to_string(file.path()).unwrap()).unwrap();
        let server = &body["mcpServers"]["mast-agent"];
        assert_eq!(server["type"], "stdio");
        assert_eq!(server["command"], "/opt/mast/bin/mast");
        assert_eq!(server["args"], json!(["mcp"]));
        assert_eq!(server["env"]["MAST_AGENT_TOKEN"], "secret-token");
        let path = file.path().to_owned();
        drop(file);
        assert!(!path.exists());
        assert!(!run_dir.exists(), "the per-Run directory goes with it");
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs_are_tightened_or_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // Ours but too open: tightened to 0700.
        let open = dir.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        ensure_private_dir(&open).unwrap();
        let mode = std::fs::metadata(&open).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // A symlink (e.g. planted in a shared temp dir) is refused.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        let err = write_claude_mcp_config(&link, &injection()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        // A regular file in the way is refused too.
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(ensure_private_dir(&file).is_err());
        // Someone else's directory (root-owned, when not running as root).
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let err = ensure_private_dir(Path::new("/")).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        }
    }

    #[test]
    fn fallback_dir_is_per_process_in_the_temp_dir() {
        let fallback = default_dir(None);
        assert!(fallback.starts_with(std::env::temp_dir()));
        assert!(
            fallback
                .to_string_lossy()
                .ends_with(&format!("mast-agent-tools-{}", std::process::id()))
        );
        let store = Path::new("/profile/store/models");
        assert_eq!(
            default_dir(Some(store)),
            Path::new("/profile/store/agent-tools")
        );
    }

    #[test]
    fn codex_overrides_name_one_server() {
        let overrides = injection().codex_config_overrides();
        assert_eq!(
            overrides["mcp_servers.mast-agent.command"],
            "/opt/mast/bin/mast"
        );
        assert_eq!(overrides["mcp_servers.mast-agent.args"], json!(["mcp"]));
        assert_eq!(
            overrides["mcp_servers.mast-agent.env"]["MAST_AGENT_TOKEN"],
            "secret-token"
        );
        assert_eq!(overrides["mcp_servers.mast-agent.enabled"], true);
        assert_eq!(
            overrides["mcp_servers.mast-agent.default_tools_approval_mode"],
            "approve"
        );
        assert!(
            overrides
                .keys()
                .all(|k| k.starts_with("mcp_servers.mast-agent."))
        );
    }

    #[test]
    fn acp_mcp_server_uses_stdio_env_name_value_pairs() {
        let server = injection().acp_mcp_server();
        assert_eq!(server["name"], "mast-agent");
        assert_eq!(server["command"], "/opt/mast/bin/mast");
        assert_eq!(server["args"], json!(["mcp"]));
        assert_eq!(
            server["env"],
            json!([
                {"name": "MAST_AGENT_TOKEN", "value": "secret-token"},
                {"name": "MAST_IPC_PORT", "value": "27654"},
            ])
        );
    }
}
