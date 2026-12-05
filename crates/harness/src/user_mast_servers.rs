//! The user's own `mast mcp` servers in a Mast-launched chat.
//!
//! A user who registers `mast mcp` (or `mast mcp --peer <device>`) in their
//! CLI config gets that server in every session, including each chat Mast
//! starts. There it duplicates the chat's own `mast-agent` server (which
//! carries the chat's grant, reach and `peer` routing) and costs one more
//! `mast mcp` process per server per chat. So a Mast-launched run leaves them
//! out unless the Space opts back in
//! ([`crate::AgentToolsInjection::keep_user_mast_servers`]).
//!
//! The user's files are only read, never written, and only the run Mast
//! starts is affected:
//!
//! - Claude Code: the servers are named in `deniedMcpServers` in the run's
//!   own `--settings` (flag scope). Every other server, from any scope, still
//!   loads; no `--strict-mcp-config`.
//! - Codex: `mcp_servers.<name>.enabled = false` in the thread's own `config`
//!   override layer.
//!
//! A server is the user's `mast mcp` when its command is a `mast` (or
//! `zeron`) executable and its first argument is `mcp`, whatever it is named.

use std::path::Path;

use serde_json::Value;

/// Whether `command args…` starts the Mast MCP server.
pub fn is_mast_mcp_command<S: AsRef<str>>(command: &str, args: &[S]) -> bool {
    // Split on both separators: a config can hold a Windows path whatever the host.
    let name = command.trim().rsplit(['/', '\\']).next().unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(stem, "mast" | "zeron") && args.first().is_some_and(|arg| arg.as_ref() == "mcp")
}

fn json_server_is_mast(server: &Value) -> bool {
    let Some(command) = server.get("command").and_then(Value::as_str) else {
        return false;
    };
    let args: Vec<&str> = server
        .get("args")
        .and_then(Value::as_array)
        .map(|args| args.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    is_mast_mcp_command(command, &args)
}

fn push_mast_names(servers: Option<&Value>, exclude: &str, names: &mut Vec<String>) {
    let Some(servers) = servers.and_then(Value::as_object) else {
        return;
    };
    for (name, server) in servers {
        if name != exclude && json_server_is_mast(server) && !names.contains(name) {
            names.push(name.clone());
        }
    }
}

/// The names of the user's `mast mcp` servers a Claude Code session in `cwd`
/// would start: user scope (`mcpServers` of `.claude.json`), local scope
/// (`projects[cwd].mcpServers`) and project scope (`<cwd>/.mcp.json`).
/// `exclude` is the injected server's own name, never dropped.
pub fn claude_user_mast_servers(
    claude_json: Option<&Value>,
    mcp_json: Option<&Value>,
    cwd: &str,
    exclude: &str,
) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(config) = claude_json {
        push_mast_names(config.get("mcpServers"), exclude, &mut names);
        let project = config
            .get("projects")
            .and_then(|projects| projects.get(cwd.trim_end_matches('/')));
        push_mast_names(project.and_then(|p| p.get("mcpServers")), exclude, &mut names);
    }
    push_mast_names(mcp_json.and_then(|c| c.get("mcpServers")), exclude, &mut names);
    names.sort();
    names
}

/// Read the files [`claude_user_mast_servers`] looks at: `config_dir` holds
/// `.claude.json` (`CLAUDE_CONFIG_DIR`, else the home directory). Unreadable
/// or malformed files count as empty.
pub fn read_claude_user_mast_servers(config_dir: Option<&Path>, cwd: &str, exclude: &str) -> Vec<String> {
    let read = |path: &Path| {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    };
    let claude_json = config_dir.and_then(|dir| read(&dir.join(".claude.json")));
    let mcp_json = (!cwd.is_empty())
        .then(|| read(&Path::new(cwd).join(".mcp.json")))
        .flatten();
    claude_user_mast_servers(claude_json.as_ref(), mcp_json.as_ref(), cwd, exclude)
}

/// `deniedMcpServers` for a Claude run's `--settings`: one `serverName` entry
/// per name. `None` when there is nothing to deny.
pub fn claude_denied_servers(names: &[String]) -> Option<Value> {
    (!names.is_empty()).then(|| {
        Value::Array(
            names
                .iter()
                .map(|name| serde_json::json!({ "serverName": name }))
                .collect(),
        )
    })
}

/// The names of the user's `mast mcp` servers in a Codex `config.toml`
/// (`[mcp_servers.<name>]`), apart from `exclude`.
pub fn codex_user_mast_servers(config: &toml::Value, exclude: &str) -> Vec<String> {
    let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    let mut names: Vec<String> = servers
        .iter()
        .filter(|(name, _)| name.as_str() != exclude)
        .filter(|(_, server)| {
            let command = server.get("command").and_then(toml::Value::as_str).unwrap_or_default();
            let args: Vec<&str> = server
                .get("args")
                .and_then(toml::Value::as_array)
                .map(|args| args.iter().filter_map(toml::Value::as_str).collect())
                .unwrap_or_default();
            is_mast_mcp_command(command, &args)
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

/// Read `<codex_dir>/config.toml` for [`codex_user_mast_servers`].
pub fn read_codex_user_mast_servers(codex_dir: Option<&Path>, exclude: &str) -> Vec<String> {
    codex_dir
        .and_then(|dir| std::fs::read_to_string(dir.join("config.toml")).ok())
        .and_then(|text| text.parse::<toml::Value>().ok())
        .map(|config| codex_user_mast_servers(&config, exclude))
        .unwrap_or_default()
}

/// The thread `config` overrides that keep `names` from starting.
pub fn codex_disable_overrides(names: &[String]) -> serde_json::Map<String, Value> {
    names
        .iter()
        .map(|name| (format!("mcp_servers.{name}.enabled"), Value::Bool(false)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_mast_mcp_by_command_not_name() {
        assert!(is_mast_mcp_command("/home/u/.local/bin/mast", &["mcp"]));
        assert!(is_mast_mcp_command("mast", &["mcp", "--peer", "desktop"]));
        assert!(is_mast_mcp_command("/Applications/Zeron.app/Contents/MacOS/zeron", &["mcp"]));
        assert!(is_mast_mcp_command("C:\\Mast\\mast.exe", &["mcp"]));
        assert!(!is_mast_mcp_command("/usr/bin/mast", &["serve"]));
        assert!(!is_mast_mcp_command("/usr/bin/mast", &[] as &[&str]));
        assert!(!is_mast_mcp_command("npx", &["mast", "mcp"]));
        assert!(!is_mast_mcp_command("/usr/bin/mastodon", &["mcp"]));
        assert!(is_mast_mcp_command("C:/Mast/Mast.EXE", &["mcp"]));
        assert!(!is_mast_mcp_command("C:\\Tools\\mast-helper.exe", &["mcp"]));
    }

    #[test]
    fn claude_scopes_are_all_read_and_others_kept() {
        let claude_json = json!({
            "mcpServers": {
                "mast-local": {"type": "stdio", "command": "/home/u/.local/bin/mast", "args": ["mcp"]},
                "mast-desktop": {"command": "/home/u/.local/bin/mast", "args": ["mcp", "--peer", "desktop"]},
                "renamed": {"command": "mast", "args": ["mcp"]},
                "github": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"]},
                "mast-agent": {"command": "/home/u/.local/bin/mast", "args": ["mcp"]},
                "remote": {"type": "http", "url": "https://example.com/mcp"}
            },
            "projects": {
                "/work/app": {"mcpServers": {"local-mast": {"command": "mast", "args": ["mcp"]}}},
                "/work/other": {"mcpServers": {"other-mast": {"command": "mast", "args": ["mcp"]}}}
            }
        });
        let mcp_json = json!({"mcpServers": {
            "project-mast": {"command": "./bin/mast", "args": ["mcp"]},
            "db": {"command": "pg-mcp"}
        }});
        let names = claude_user_mast_servers(Some(&claude_json), Some(&mcp_json), "/work/app/", "mast-agent");
        assert_eq!(names, ["local-mast", "mast-desktop", "mast-local", "project-mast", "renamed"]);
        assert_eq!(
            claude_denied_servers(&names).unwrap()[0],
            json!({"serverName": "local-mast"})
        );
        assert!(claude_denied_servers(&[]).is_none());
        assert!(claude_user_mast_servers(None, None, "/x", "mast-agent").is_empty());
    }

    #[test]
    fn codex_config_servers_are_disabled_by_name() {
        let config: toml::Value = r#"
            model = "gpt"
            [mcp_servers.mast-desktop]
            command = "/home/u/.local/bin/mast"
            args = ["mcp", "--peer", "desktop"]
            [mcp_servers.figma]
            command = "figma-mcp"
            [mcp_servers.mast-agent]
            command = "/home/u/.local/bin/mast"
            args = ["mcp"]
        "#
        .parse()
        .unwrap();
        let names = codex_user_mast_servers(&config, "mast-agent");
        assert_eq!(names, ["mast-desktop"]);
        let overrides = codex_disable_overrides(&names);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides["mcp_servers.mast-desktop.enabled"], json!(false));
    }

    #[test]
    fn reads_the_files_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("proj");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(
            dir.path().join(".claude.json"),
            json!({"mcpServers": {"mast-local": {"command": "mast", "args": ["mcp"]}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            cwd.join(".mcp.json"),
            json!({"mcpServers": {"p": {"command": "mast", "args": ["mcp"]}}}).to_string(),
        )
        .unwrap();
        let names = read_claude_user_mast_servers(Some(dir.path()), cwd.to_str().unwrap(), "mast-agent");
        assert_eq!(names, ["mast-local", "p"]);
        std::fs::write(
            dir.path().join("config.toml"),
            "[mcp_servers.mast-local]\ncommand = \"mast\"\nargs = [\"mcp\"]\n",
        )
        .unwrap();
        assert_eq!(read_codex_user_mast_servers(Some(dir.path()), "mast-agent"), ["mast-local"]);
        assert!(read_codex_user_mast_servers(Some(&dir.path().join("missing")), "mast-agent").is_empty());
    }
}
