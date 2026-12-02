use mast_proto::{
    HarnessId,
    context_profile::{Capability, ContextProfile},
};
use serde_json::{Map, Value, json};

use crate::context_profile::warn_unmapped;

pub(super) fn restricts_writes(profile: &ContextProfile) -> bool {
    profile
        .capabilities
        .as_ref()
        .is_some_and(|caps| !caps.contains(&Capability::Edit))
}

/// Translate the shared launch policy: the role default when the profile does
/// not set `capabilities`, plus a one-time log for `extra_tools`, which are
/// Claude-native names Codex cannot add.
pub(super) fn apply_launch_policy(
    params: &mut Map<String, Value>,
    profile: Option<&ContextProfile>,
    policy: Option<&crate::agent_tools::LaunchToolPolicy>,
) {
    let Some(tools) = crate::launch_policy::resolve(profile, policy) else { return };
    if !tools.from_profile {
        apply_capabilities(params, &tools.capabilities);
    }
    for tool in &tools.extra_tools {
        warn_unmapped(HarnessId::Codex, &format!("extra_tools:{tool}"));
    }
}

pub(super) fn apply(params: &mut Map<String, Value>, profile: &ContextProfile) {
    if let Some(caps) = &profile.capabilities {
        apply_capabilities(params, caps);
    }
    if profile.servers.is_some() || profile.capabilities.is_some() {
        // Apps and plugins register MCP tools outside the mcp_servers table.
        let config = params.entry("config").or_insert_with(|| json!({}));
        config["features.apps"] = json!(false);
        config["features.plugins"] = json!(false);
    }
    if let Some(enabled) = profile.memory_index {
        params.entry("config").or_insert_with(|| json!({}))["features.memories"] = json!(enabled);
    }
    if profile.settings_sources.is_some() {
        warn_unmapped(HarnessId::Codex, "settings_sources");
    }
}

fn apply_capabilities(params: &mut Map<String, Value>, caps: &[Capability]) {
    {
        let config = params.entry("config").or_insert_with(|| json!({}));
        config["features.shell_tool"] = json!(caps.contains(&Capability::Shell));
        config["web_search"] = json!(if caps.contains(&Capability::Web) {
            "cached"
        } else {
            "disabled"
        });
        let subagents = caps.contains(&Capability::Subagents);
        config["agents.enabled"] = json!(subagents);
        if !subagents {
            config["features.multi_agent"] = json!(false);
            config["features.multi_agent_v2"] = json!(false);
        }
        config["features.browser_use"] = json!(caps.contains(&Capability::Browser));
        if !caps.contains(&Capability::Browser) {
            config["features.computer_use"] = json!(false);
        }
        for cap in caps {
            match cap {
                Capability::Search if !caps.contains(&Capability::Shell) => {
                    warn_unmapped(HarnessId::Codex, "search without shell")
                }
                Capability::Unknown(name) => warn_unmapped(HarnessId::Codex, name),
                _ => {}
            }
        }
    }
}

pub(super) fn warn_missing_servers(
    profile: &ContextProfile,
    configured: Option<&Map<String, Value>>,
    injected: Option<&crate::AgentToolsInjection>,
) {
    let servers = profile
        .servers
        .iter()
        .flatten()
        .map(|name| (name.as_str(), name.strip_prefix("user:").unwrap_or(name)));
    for (entry, name) in servers {
        if crate::context_profile::allows_server(profile, name)
            && !injected.is_some_and(|tools| tools.server_name == name)
            && !configured.is_some_and(|servers| servers.contains_key(name))
        {
            warn_unmapped(HarnessId::Codex, entry);
        }
    }
    for cap in profile.capabilities.iter().flatten() {
        if let Capability::Mcp(name) = cap
            && crate::context_profile::allows_server(profile, name)
            && !injected.is_some_and(|tools| tools.server_name == *name)
            && !configured.is_some_and(|servers| servers.contains_key(name))
        {
            warn_unmapped(HarnessId::Codex, &format!("mcp:{name}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_controls_tools_without_losing_existing_thread_overrides() {
        let profile = ContextProfile {
            capabilities: Some(vec![Capability::Shell, Capability::Web]),
            memory_index: Some(false),
            ..Default::default()
        };
        let mut params =
            Map::from_iter([("config".into(), json!({"model_context_window": 100000}))]);
        apply(&mut params, &profile);
        let config = &params["config"];
        assert_eq!(config["features.shell_tool"], true);
        assert_eq!(config["web_search"], "cached");
        assert_eq!(config["features.multi_agent_v2"], false);
        assert_eq!(config["features.memories"], false);
        assert_eq!(config["model_context_window"], 100000);
        assert!(restricts_writes(&profile));
        assert!(!restricts_writes(&ContextProfile::default()));
    }

    #[test]
    fn launch_policy_maps_the_role_default_and_defers_to_a_profile() {
        let policy = crate::agent_tools::LaunchToolPolicy {
            role: mast_proto::LaunchRole::Worker,
            extra_tools: vec!["Skill".into()],
        };
        let mut params = Map::new();
        apply_launch_policy(&mut params, None, Some(&policy));
        let config = &params["config"];
        assert_eq!(config["features.shell_tool"], true);
        assert_eq!(config["agents.enabled"], true);
        assert_eq!(config["web_search"], "disabled");
        assert_eq!(config["features.browser_use"], false);
        // A profile that sets capabilities wins; the policy adds nothing.
        let profile = ContextProfile {
            capabilities: Some(vec![Capability::Shell]),
            ..Default::default()
        };
        let mut params = Map::new();
        apply_launch_policy(&mut params, Some(&profile), Some(&policy));
        assert!(params.is_empty());
        // No policy, no profile capabilities: Codex defaults untouched.
        let mut params = Map::new();
        apply_launch_policy(&mut params, None, None);
        assert!(params.is_empty());
    }
}
