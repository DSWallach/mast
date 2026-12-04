//! User-config skills and hooks for one launch (T8, D-92, D-102).
//!
//! The engine reads the synced store (`docs/internal/user-config.md`) and
//! hands each run the rows that apply to it: enabled, unarchived, complete
//! skills and enabled, unarchived hooks whose `harnesses` include the
//! launch's harness and, for hooks, whose `devices` include this device. The
//! adapter delivers them through the harness's own mechanism; Mast runs no
//! hook engine. A row that names a harness without a native mechanism is
//! skipped with a "not supported on <harness>" note.

use mast_harness::agent_tools::{
    LaunchHook, LaunchSkill, LaunchSkillFile, UserConfigLaunch, declared_user_config_support,
    user_config_unsupported_note,
};
use mast_proto::HarnessId;
use mast_proto::user_config::{HarnessScope, UserHook, UserSkill};

/// The store's id for a harness (`claude-code`, `codex`, ...).
pub fn harness_store_id(harness: HarnessId) -> String {
    serde_json::to_value(harness)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// What a launch delivers, plus one note per skipped row the user asked for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeliveryPlan {
    pub launch: UserConfigLaunch,
    /// For example `Skill "release-notes": not supported on Codex`.
    pub notes: Vec<String>,
}

/// Only a list that names the harness asks for it explicitly; `"all"` means
/// every harness that supports the feature, so an unsupported one is
/// skipped silently.
fn named(scope: &HarnessScope, harness_id: &str) -> bool {
    matches!(scope, HarnessScope::Only(ids) if ids.iter().any(|id| id == harness_id))
}

/// Pick the skills and hooks for one launch of `harness` on `device_id`.
pub fn plan(
    skills: &[UserSkill],
    hooks: &[UserHook],
    device_id: &str,
    harness: HarnessId,
    harness_name: &str,
) -> DeliveryPlan {
    let support = declared_user_config_support(harness);
    let harness_id = harness_store_id(harness);
    let mut out = DeliveryPlan::default();
    // Oldest first, so when two names differ only by case the adapter keeps
    // the older skill whatever order the store lists them in.
    let mut skills: Vec<&UserSkill> = skills.iter().collect();
    skills.sort_by(|a, b| (a.meta.created_at, &a.id).cmp(&(b.meta.created_at, &b.id)));
    for skill in skills {
        if !skill.enabled || skill.meta.archived_at.is_some() || !skill.harnesses.includes(&harness_id) {
            continue;
        }
        if !support.skills {
            if named(&skill.harnesses, &harness_id) {
                out.notes.push(format!(
                    "Skill \"{}\": {}",
                    skill.name,
                    user_config_unsupported_note(harness_name)
                ));
            }
            continue;
        }
        // A revision still syncing is skipped; the next launch picks it up.
        let files: Option<Vec<LaunchSkillFile>> = skill
            .complete
            .then(|| {
                skill
                    .files
                    .iter()
                    .map(|file| {
                        Some(LaunchSkillFile {
                            path: file.path.clone(),
                            content: file.content.clone()?,
                            executable: file.executable,
                        })
                    })
                    .collect()
            })
            .flatten();
        match files {
            Some(files) => out.launch.skills.push(LaunchSkill { name: skill.name.clone(), files }),
            None => tracing::debug!(skill = %skill.name, "user skill still syncing; not delivered"),
        }
    }
    for hook in hooks {
        if !hook.runs_on(device_id, &harness_id) {
            continue;
        }
        if !support.hooks {
            if named(&hook.harnesses, &harness_id) {
                out.notes.push(format!(
                    "Hook {} {}: {}",
                    hook.event,
                    hook.matcher.as_deref().unwrap_or("*"),
                    user_config_unsupported_note(harness_name)
                ));
            }
            continue;
        }
        out.launch.hooks.push(LaunchHook {
            event: hook.event.clone(),
            matcher: hook.matcher.clone(),
            command: hook.command.clone(),
            timeout_secs: hook.timeout_secs,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::user_config::{DeviceScope, UserConfigMeta, UserSkillFile};

    fn skill(name: &str, harnesses: HarnessScope) -> UserSkill {
        UserSkill {
            id: format!("s-{name}"),
            revision: "r1".into(),
            complete: true,
            name: name.into(),
            description: String::new(),
            enabled: true,
            harnesses,
            files: vec![UserSkillFile {
                id: "f".into(),
                skill_id: format!("s-{name}"),
                path: "SKILL.md".into(),
                content: Some("---\nname: x\n---\nbody".into()),
                size: 1,
                content_hash: String::new(),
                executable: false,
                meta: UserConfigMeta::default(),
            }],
            meta: UserConfigMeta::default(),
        }
    }

    fn hook(event: &str, devices: DeviceScope, harnesses: HarnessScope) -> UserHook {
        UserHook {
            id: format!("h-{event}"),
            event: event.into(),
            matcher: Some("Bash".into()),
            command: "true".into(),
            timeout_secs: Some(5),
            enabled: true,
            harnesses,
            devices,
            meta: UserConfigMeta::default(),
        }
    }

    #[test]
    fn user_config_passthrough_plan_filters_by_state_device_and_harness() {
        let mut disabled = skill("off", HarnessScope::All);
        disabled.enabled = false;
        let mut archived = skill("gone", HarnessScope::All);
        archived.meta.archived_at = Some(1);
        let mut syncing = skill("syncing", HarnessScope::All);
        syncing.complete = false;
        let skills = vec![
            skill("notes", HarnessScope::All),
            skill("codex-only", HarnessScope::Only(vec!["codex".into()])),
            disabled,
            archived,
            syncing,
        ];
        let mut off_hook = hook("postToolUse", DeviceScope::All, HarnessScope::All);
        off_hook.enabled = false;
        let hooks = vec![
            hook("preToolUse", DeviceScope::Only(vec!["dev-a".into()]), HarnessScope::All),
            hook("stop", DeviceScope::Only(vec!["dev-b".into()]), HarnessScope::All),
            off_hook,
        ];
        let plan = plan(&skills, &hooks, "dev-a", HarnessId::ClaudeCode, "Claude Code");
        assert_eq!(plan.launch.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["notes"]);
        assert_eq!(plan.launch.skills[0].files[0].path, "SKILL.md");
        assert_eq!(plan.launch.hooks.len(), 1);
        assert_eq!(plan.launch.hooks[0].event, "preToolUse");
        assert_eq!(plan.launch.hooks[0].timeout_secs, Some(5));
        assert!(plan.notes.is_empty());
    }

    #[test]
    fn user_config_passthrough_unsupported_harness_skips_with_a_note() {
        let skills = vec![
            skill("everywhere", HarnessScope::All),
            skill("named", HarnessScope::Only(vec!["opencode".into(), "claude-code".into()])),
        ];
        let hooks = vec![
            hook("preToolUse", DeviceScope::All, HarnessScope::All),
            hook("stop", DeviceScope::All, HarnessScope::Only(vec!["opencode".into()])),
        ];
        let plan = plan(&skills, &hooks, "dev-a", HarnessId::Opencode, "opencode");
        assert!(plan.launch.is_empty());
        assert_eq!(
            plan.notes,
            [
                "Skill \"named\": not supported on opencode".to_owned(),
                "Hook stop Bash: not supported on opencode".to_owned(),
            ]
        );
    }

    #[test]
    fn user_config_passthrough_codex_gets_skills_but_not_hooks() {
        let skills = vec![skill("notes", HarnessScope::All)];
        let hooks = vec![hook("stop", DeviceScope::All, HarnessScope::Only(vec!["codex".into()]))];
        let plan = plan(&skills, &hooks, "dev-a", HarnessId::Codex, "Codex");
        assert_eq!(plan.launch.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["notes"]);
        assert!(plan.launch.hooks.is_empty());
        assert_eq!(plan.notes, ["Hook stop Bash: not supported on Codex".to_owned()]);
    }

    #[test]
    fn user_config_passthrough_lists_skills_oldest_first() {
        let mut newer = skill("Notes", HarnessScope::All);
        newer.meta.created_at = 20;
        let mut older = skill("notes", HarnessScope::All);
        older.meta.created_at = 10;
        let plan = plan(&[newer, older], &[], "dev-a", HarnessId::ClaudeCode, "Claude Code");
        assert_eq!(plan.launch.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["notes", "Notes"]);
    }

    #[test]
    fn user_config_passthrough_disabling_a_hook_drops_it_from_the_next_plan() {
        let mut hooks = vec![hook("preToolUse", DeviceScope::All, HarnessScope::All)];
        let first = plan(&[], &hooks, "dev-a", HarnessId::ClaudeCode, "Claude Code");
        assert_eq!(first.launch.hooks.len(), 1);
        hooks[0].enabled = false;
        let next = plan(&[], &hooks, "dev-a", HarnessId::ClaudeCode, "Claude Code");
        assert!(next.launch.hooks.is_empty());
    }

    #[test]
    fn user_config_passthrough_store_ids_match_the_wire() {
        assert_eq!(harness_store_id(HarnessId::ClaudeCode), "claude-code");
        assert_eq!(harness_store_id(HarnessId::Codex), "codex");
    }
}
