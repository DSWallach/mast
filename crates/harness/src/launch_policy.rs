//! The lean launch tool policy, shared by every harness.
//!
//! An autonomous run (a child with a required report) starts with Mast's
//! core capabilities plus subagents instead of the harness's full built-in
//! tool list. A Space profile's explicit `capabilities` replaces that default;
//! the task spec's `extra_tools` are added on top. This module decides *what*
//! the run gets; each adapter only translates the result into its own native
//! form (Claude `--tools`, Codex `config` flags) and logs once for anything
//! it cannot restrict.

use mast_proto::{
    HarnessId,
    context_profile::{Capability, ContextProfile},
};

use crate::{agent_tools::LaunchToolPolicy, context_profile::warn_unmapped};

/// What a run is allowed to use, once the profile and the engine's policy are
/// combined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchTools {
    pub capabilities: Vec<Capability>,
    /// The task spec's `extra_tools`: harness-native tool names, added on top.
    pub extra_tools: Vec<String>,
    /// True when the capabilities came from the Space profile, not the default.
    pub from_profile: bool,
}

/// The default every autonomous role gets: core tools, `mast-agent`'s MCP
/// tools and subagents. A role can only narrow it through a profile.
pub(crate) fn default_capabilities(_role: mast_proto::LaunchRole) -> Vec<Capability> {
    vec![
        Capability::Shell,
        Capability::Edit,
        Capability::Search,
        Capability::Mcp("mast-agent".into()),
        Capability::Subagents,
    ]
}

/// `None` leaves the harness's own defaults alone (no profile capabilities,
/// no autonomous-run policy).
pub(crate) fn resolve(
    profile: Option<&ContextProfile>,
    policy: Option<&LaunchToolPolicy>,
) -> Option<LaunchTools> {
    let extra_tools = policy.map(|policy| policy.extra_tools.clone()).unwrap_or_default();
    match profile.and_then(|profile| profile.capabilities.as_ref()) {
        Some(capabilities) => Some(LaunchTools {
            capabilities: capabilities.clone(),
            extra_tools,
            from_profile: true,
        }),
        None => policy.map(|policy| LaunchTools {
            capabilities: default_capabilities(policy.role),
            extra_tools,
            from_profile: false,
        }),
    }
}

/// For a harness with no native tool restriction: say so once, instead of
/// pretending the policy was applied.
pub(crate) fn warn_unenforced(
    harness: HarnessId,
    profile: Option<&ContextProfile>,
    policy: Option<&LaunchToolPolicy>,
) {
    if policy.is_some() && resolve(profile, policy).is_some_and(|tools| !tools.from_profile) {
        warn_unmapped(harness, "lean launch tool policy");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::LaunchRole;

    fn policy(role: LaunchRole, extra: &[&str]) -> LaunchToolPolicy {
        LaunchToolPolicy { role, extra_tools: extra.iter().map(ToString::to_string).collect() }
    }

    #[test]
    fn role_default_profile_override_and_extras() {
        let default = [
            Capability::Shell,
            Capability::Edit,
            Capability::Search,
            Capability::Mcp("mast-agent".into()),
            Capability::Subagents,
        ];
        let profile = ContextProfile {
            capabilities: Some(vec![Capability::Search]),
            ..Default::default()
        };
        for role in [
            LaunchRole::Worker,
            LaunchRole::Reviewer,
            LaunchRole::Verifier,
            LaunchRole::Coordinator,
        ] {
            let tools = resolve(None, Some(&policy(role, &["Skill"]))).unwrap();
            assert_eq!((tools.capabilities.as_slice(), tools.from_profile), (&default[..], false));
            assert_eq!(tools.extra_tools, ["Skill"]);
            // An explicit profile replaces the default (and may drop subagents)...
            let tools = resolve(Some(&profile), Some(&policy(role, &["Skill"]))).unwrap();
            assert_eq!(tools.capabilities, [Capability::Search]);
            assert!(tools.from_profile);
            assert_eq!(tools.extra_tools, ["Skill"]);
            // ...but a profile without capabilities keeps it.
            let tools = resolve(Some(&ContextProfile::default()), Some(&policy(role, &[]))).unwrap();
            assert_eq!(tools.capabilities, default);
        }
        // Profile alone, or nothing at all.
        assert_eq!(resolve(Some(&profile), None).unwrap().extra_tools, Vec::<String>::new());
        assert!(resolve(None, None).is_none());
        assert!(resolve(Some(&ContextProfile::default()), None).is_none());
    }
}
