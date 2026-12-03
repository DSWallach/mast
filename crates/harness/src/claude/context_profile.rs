use mast_proto::{
    HarnessId,
    context_profile::{Capability, ContextProfile, SettingsSource},
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};
use tokio::process::Command;

use crate::{AgentToolsInjection, agent_tools::McpConfigFile};

use crate::context_profile::warn_unmapped;

pub(super) fn restricts_mcp(profile: &ContextProfile) -> bool {
    profile.servers.is_some() || profile.capabilities.is_some()
}

pub(super) fn apply_mcp(
    cmd: &mut Command,
    profile: &ContextProfile,
    tools: Option<&AgentToolsInjection>,
    dir: &Path,
) -> std::io::Result<McpConfigFile> {
    let config_path = child_env(cmd, "CLAUDE_CONFIG_DIR")
        .or_else(|| child_env(cmd, "HOME"))
        .or_else(|| crate::executable::home_dir().map(PathBuf::into_os_string))
        .map(|dir| PathBuf::from(dir).join(".claude.json"));
    let config = config_path
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let configured = config
        .as_ref()
        .and_then(|value| value["mcpServers"].as_object());
    let mut servers = Map::new();
    let explicit = profile
        .servers
        .iter()
        .flatten()
        .filter_map(|entry| entry.strip_prefix("user:"));
    let capabilities = profile
        .capabilities
        .iter()
        .flatten()
        .filter_map(|cap| match cap {
            Capability::Mcp(name) if !matches!(name.as_str(), "mast-agent" | "mast-peer") => {
                Some(name.as_str())
            }
            _ => None,
        });
    for name in explicit.chain(capabilities) {
        if crate::context_profile::allows_server(profile, name) {
            if let Some(config) = configured.and_then(|servers| servers.get(name)) {
                servers.insert(name.to_owned(), config.clone());
            } else {
                warn_unmapped(HarnessId::ClaudeCode, &format!("mcp:{name}"));
            }
        }
    }
    if let Some(tools) = tools {
        servers.insert(tools.server_name.clone(), tools.claude_server_config());
    }
    let file = crate::agent_tools::write_claude_mcp_servers(dir, servers)?;
    cmd.arg("--strict-mcp-config")
        .arg("--mcp-config")
        .arg(file.path());
    Ok(file)
}

fn child_env(cmd: &Command, key: &str) -> Option<OsString> {
    match cmd.as_std().get_envs().find(|(name, _)| *name == key) {
        Some((_, value)) => value.map(ToOwned::to_owned),
        None => std::env::var_os(key),
    }
    .filter(|value| !value.is_empty())
}

/// Claude built-in tool names for a capability list (deduplicated, in order).
pub(super) fn tools_for(capabilities: &[Capability]) -> Vec<&'static str> {
    let mut tools = Vec::new();
    for capability in capabilities {
        let mapped: &[&str] = match capability {
            Capability::Shell => &["Bash"],
            Capability::Edit => &["Read", "Edit", "Write"],
            Capability::Search => &["Read", "Grep", "Glob"],
            Capability::Web => &["WebSearch", "WebFetch"],
            Capability::Subagents => &["Agent"],
            Capability::Browser => &[],
            Capability::Mcp(_) => &["ToolSearch"],
            Capability::Unknown(name) => {
                warn_unmapped(HarnessId::ClaudeCode, name);
                &[]
            }
        };
        for tool in mapped {
            if !tools.contains(tool) {
                tools.push(*tool);
            }
        }
    }
    tools
}

/// Everything but `--tools`, which `claude_tools_arg` emits for the run.
pub(super) fn apply(cmd: &mut Command, profile: &ContextProfile) {
    if let Some(capabilities) = &profile.capabilities {
        cmd.arg(if capabilities.contains(&Capability::Browser) {
            "--chrome"
        } else {
            "--no-chrome"
        });
    }
    if let Some(sources) = &profile.settings_sources {
        apply_settings_sources(cmd, sources);
    }
    if let Some(enabled) = profile.memory_index {
        cmd.env(
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            if enabled { "0" } else { "1" },
        );
    }
}

pub(super) fn apply_settings_sources(cmd: &mut Command, sources: &[SettingsSource]) {
    let sources: Vec<_> = sources
        .iter()
        .map(|source| match source {
            SettingsSource::User => "user",
            SettingsSource::Project => "project",
            SettingsSource::Local => "local",
        })
        .collect();
    cmd.arg("--setting-sources").arg(sources.join(","));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_capability_maps_to_no_tool_and_keeps_the_known_ones() {
        let mapped = tools_for(&[
            Capability::Unknown("claude-tools-future".into()),
            Capability::Edit,
            Capability::Unknown("claude-tools-future".into()),
        ]);
        assert_eq!(mapped.join(","), "Read,Edit,Write");
    }

    #[test]
    fn profile_sets_native_tools_sources_and_memory() {
        let mut command = Command::new("claude");
        apply(
            &mut command,
            &ContextProfile {
                capabilities: Some(vec![
                    Capability::Edit,
                    Capability::Search,
                    Capability::Unknown("future".into()),
                ]),
                servers: Some(vec![]),
                settings_sources: Some(vec![SettingsSource::Project, SettingsSource::Local]),
                memory_index: Some(false),
                ..Default::default()
            },
        );
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            tools_for(&[Capability::Edit, Capability::Search]).join(","),
            "Read,Edit,Write,Grep,Glob"
        );
        assert_eq!(
            args,
            [
                "--no-chrome",
                "--setting-sources",
                "project,local",
            ]
        );
        assert_eq!(
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == "CLAUDE_CODE_DISABLE_AUTO_MEMORY")
                .unwrap()
                .1
                .unwrap(),
            "1",
        );
    }
}
