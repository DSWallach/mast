use mast_proto::{
    HarnessId,
    context_profile::{Capability, ContextProfile, SettingsSource},
};

use crate::context_profile::warn_unmapped;

pub(super) fn tools(profile: &ContextProfile) -> Option<Vec<&'static str>> {
    let mut tools = Vec::new();
    for capability in profile.capabilities.as_ref()? {
        // Public names supported by the pinned Cursor SDK.
        let mapped: &[&str] = match capability {
            Capability::Shell => &["shell"],
            Capability::Edit => &["read", "edit", "delete"],
            Capability::Search => &["read", "grep", "glob", "ls"],
            Capability::Web => &["webSearch", "webFetch"],
            Capability::Subagents => &["task"],
            Capability::Mcp(name) if crate::context_profile::allows_server(profile, name) => {
                if name != "mast-agent" {
                    warn_unmapped(HarnessId::Cursor, &format!("mcp:{name}"));
                }
                &["mcp"]
            }
            Capability::Mcp(_) => &[],
            other => {
                warn_unmapped(
                    HarnessId::Cursor,
                    &crate::context_profile::capability_name(other),
                );
                &[]
            }
        };
        for tool in mapped {
            if !tools.contains(tool) {
                tools.push(*tool);
            }
        }
    }
    Some(tools)
}

pub(super) fn settings_sources(profile: &ContextProfile) -> Option<Vec<&'static str>> {
    if profile.memory_index.is_some() {
        warn_unmapped(HarnessId::Cursor, "memory_index");
    }
    if let Some(servers) = &profile.servers {
        for server in servers.iter().filter(|server| *server != "mast-agent") {
            warn_unmapped(HarnessId::Cursor, server);
        }
    }
    Some(
        profile
            .settings_sources
            .as_ref()?
            .iter()
            .filter_map(|source| match source {
                SettingsSource::User => Some("user"),
                SettingsSource::Project => Some("project"),
                SettingsSource::Local => {
                    warn_unmapped(HarnessId::Cursor, "settings_sources:local");
                    None
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_allowlist_contains_only_pinned_sdk_names() {
        let profile = ContextProfile {
            capabilities: Some(vec![
                Capability::Search,
                Capability::Edit,
                Capability::Browser,
                Capability::Unknown("future".into()),
            ]),
            settings_sources: Some(vec![SettingsSource::Project, SettingsSource::Local]),
            ..Default::default()
        };
        assert_eq!(
            tools(&profile).unwrap(),
            ["read", "grep", "glob", "ls", "edit", "delete"]
        );
        assert_eq!(settings_sources(&profile).unwrap(), ["project"]);
        assert_eq!(tools(&ContextProfile::default()), None);
    }
}
