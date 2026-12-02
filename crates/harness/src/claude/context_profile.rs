use mast_proto::{
    HarnessId,
    context_profile::{Capability, ContextProfile, SettingsSource},
};
use tokio::process::Command;

use crate::context_profile::warn_unmapped;

pub(super) fn apply(cmd: &mut Command, profile: &ContextProfile, has_mcp_config: bool) {
    if let Some(capabilities) = &profile.capabilities {
        let mut tools = Vec::new();
        for capability in capabilities {
            let mapped: &[&str] = match capability {
                Capability::Shell => &["Bash"],
                Capability::Edit => &["Read", "Edit", "Write"],
                Capability::Search => &["Read", "Grep", "Glob"],
                Capability::Web => &["WebSearch", "WebFetch"],
                Capability::Subagents => &["Agent"],
                Capability::Browser => &[],
                Capability::Mcp(server) => {
                    if server != "mast-agent" {
                        warn_unmapped(HarnessId::ClaudeCode, &format!("mcp:{server}"));
                    }
                    &["ToolSearch"]
                }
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
        cmd.arg("--tools").arg(tools.join(","));
        cmd.arg(if capabilities.contains(&Capability::Browser) {
            "--chrome"
        } else {
            "--no-chrome"
        });
    }
    if let Some(sources) = &profile.settings_sources {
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
    if let Some(enabled) = profile.memory_index {
        cmd.env(
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            if enabled { "0" } else { "1" },
        );
    }
    if let Some(servers) = &profile.servers {
        for server in servers.iter().filter(|server| *server != "mast-agent") {
            warn_unmapped(HarnessId::ClaudeCode, server);
        }
    }
    if profile.servers.is_some() || profile.capabilities.is_some() {
        cmd.arg("--strict-mcp-config");
        if !has_mcp_config {
            cmd.args(["--mcp-config", r#"{"mcpServers":{}}"#]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            false,
        );
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            args,
            [
                "--tools",
                "Read,Edit,Write,Grep,Glob",
                "--no-chrome",
                "--setting-sources",
                "project,local",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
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
