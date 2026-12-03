//! Translation shared by the launch adapters. Missing fields preserve the
//! harness defaults. An explicit empty list requests an empty allowlist.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use mast_proto::{
    HarnessId,
    context_profile::{Capability, ContextProfile},
};

pub(crate) fn allows_server(profile: &ContextProfile, name: &str) -> bool {
    let listed = profile.servers.as_ref().is_none_or(|servers| {
        servers.iter().any(|entry| {
            if matches!(name, "mast-agent" | "mast-peer") {
                entry == name
            } else {
                entry.strip_prefix("user:") == Some(name)
            }
        })
    });
    let capable = profile.capabilities.as_ref().is_none_or(|capabilities| {
        capabilities
            .iter()
            .any(|capability| matches!(capability, Capability::Mcp(server) if server == name))
    });
    listed && capable
}

pub(crate) fn injected_server<'a>(
    profile: Option<&ContextProfile>,
    tools: Option<&'a crate::AgentToolsInjection>,
) -> Option<&'a crate::AgentToolsInjection> {
    tools.filter(|tools| profile.is_none_or(|profile| allows_server(profile, &tools.server_name)))
}

/// Records that `name` is unsupported on `harness`; true only the first time.
fn first_unmapped(harness: HarnessId, name: &str) -> bool {
    static WARNED: LazyLock<Mutex<HashSet<(HarnessId, String)>>> =
        LazyLock::new(|| Mutex::new(HashSet::new()));
    WARNED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((harness, name.to_owned()))
}

pub(crate) fn warn_unmapped(harness: HarnessId, name: &str) {
    if first_unmapped(harness, name) {
        tracing::warn!(
            ?harness,
            capability = name,
            "context profile setting is unsupported by this harness"
        );
    }
}

pub(crate) fn capability_name(capability: &Capability) -> String {
    match capability {
        Capability::Shell => "shell".into(),
        Capability::Edit => "edit".into(),
        Capability::Search => "search".into(),
        Capability::Web => "web".into(),
        Capability::Subagents => "subagents".into(),
        Capability::Browser => "browser".into(),
        Capability::Mcp(server) => format!("mcp:{server}"),
        Capability::Unknown(name) => name.clone(),
    }
}

pub(crate) fn warn_best_effort(harness: HarnessId, profile: Option<&ContextProfile>) {
    let Some(profile) = profile else { return };
    for capability in profile.capabilities.iter().flatten() {
        if !matches!(capability, Capability::Mcp(server) if server == "mast-agent") {
            warn_unmapped(harness, &capability_name(capability));
        }
    }
    if let Some(servers) = &profile.servers {
        warn_unmapped(harness, "native MCP server filtering");
        for server in servers.iter().filter(|server| *server != "mast-agent") {
            warn_unmapped(harness, server);
        }
    }
    if profile.settings_sources.is_some() {
        warn_unmapped(harness, "settings_sources");
    }
    if profile.memory_index.is_some() {
        warn_unmapped(harness, "memory_index");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_allowlists_intersect_and_omitted_fields_preserve_defaults() {
        let mut profile = ContextProfile::default();
        assert!(allows_server(&profile, "mast-agent"));
        assert!(allows_server(&profile, "notes"));
        profile.servers = Some(vec!["mast-agent".into(), "user:notes".into()]);
        assert!(allows_server(&profile, "notes"));
        assert!(!allows_server(&profile, "other"));
        profile.capabilities = Some(vec![
            Capability::Mcp("other".into()),
            Capability::Mcp("mast-agent".into()),
        ]);
        assert!(allows_server(&profile, "mast-agent"));
        assert!(!allows_server(&profile, "notes"));
        assert!(!allows_server(&profile, "other"));
    }

    #[test]
    fn an_unknown_capability_logs_once_and_never_fails_the_launch() {
        // The warning gate lets the first report through and swallows repeats.
        assert!(first_unmapped(HarnessId::ClaudeCode, "log-once-future"));
        assert!(!first_unmapped(HarnessId::ClaudeCode, "log-once-future"));
        // Each harness reports a name once on its own.
        assert!(first_unmapped(HarnessId::Codex, "log-once-future"));
        assert!(!first_unmapped(HarnessId::Codex, "log-once-future"));
        // Mapping the same unknown capability again, as every launch does, is
        // not an error and contributes no tool.
        let caps = [Capability::Unknown("log-once-future".into()), Capability::Edit];
        for _ in 0..3 {
            warn_unmapped(HarnessId::ClaudeCode, "log-once-future");
            warn_best_effort(
                HarnessId::Codex,
                Some(&ContextProfile {
                    capabilities: Some(caps.to_vec()),
                    ..Default::default()
                }),
            );
        }
        assert_eq!(capability_name(&caps[0]), "log-once-future");
    }
}
