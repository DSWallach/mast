use std::io::{self, Write};
use std::path::Path;

use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::process::Command;

const SCRIPT_ENV: &str = "MAST_CLAUDE_PRECOMPACT_SCRIPT";
const SCRIPT: &str = include_str!("precompact.sh");

pub(super) struct PreCompact {
    pub(super) tokens: u64,
    dir: TempDir,
}

impl PreCompact {
    /// The hook for an autonomous run at `window`, whatever that window is:
    /// compaction at 85% applies at the native 200K and at 1M alike.
    pub(super) fn prepare(root: &Path, window: u64) -> io::Result<Option<Self>> {
        let tokens = crate::compaction::threshold_tokens(window);
        // Claude rejects values under 100K. Keep its existing window handling
        // for older chats with a custom choice too small for the flag.
        if tokens < 100_000 {
            return Ok(None);
        }

        crate::agent_tools::ensure_private_dir(root)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("claude-precompact-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(root)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(dir.path().join("precompact.sh"))?
            .write_all(SCRIPT.as_bytes())?;
        Ok(Some(Self { tokens, dir }))
    }

    pub(super) fn apply(&self, cmd: &mut Command, settings: &mut Map<String, Value>) {
        cmd.args(["--autocompact", &self.tokens.to_string()]);
        // The environment override takes precedence over the flag in Claude
        // Code. Leave the existing model suffix and 1M-disable handling intact.
        cmd.env_remove("CLAUDE_CODE_AUTO_COMPACT_WINDOW");
        cmd.env(SCRIPT_ENV, self.dir.path().join("precompact.sh"));
        push_hook(
            settings,
            "PreCompact",
            json!({
                "matcher": "auto",
                "hooks": [{ "type": "command", "command": "sh \"$MAST_CLAUDE_PRECOMPACT_SCRIPT\"" }]
            }),
        );
    }
}

/// Append one matcher group to `settings.hooks.<event>`, keeping what is there.
fn push_hook(settings: &mut Map<String, Value>, event: &str, group: Value) {
    let hooks = settings
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    if !hooks.is_object() {
        *hooks = Value::Object(Map::new());
    }
    let list = hooks
        .as_object_mut()
        .expect("hooks is an object")
        .entry(event)
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(list) = list {
        list.push(group);
    }
}

/// Claude Code's hook events (2.1.336). A settings file with an unknown event
/// fails validation, and in print mode the CLI then drops the whole file
/// silently, Mast's own settings with it, so only these are written.
const CLAUDE_HOOK_EVENTS: &[&str] = &[
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "UserPromptSubmit",
    "Notification",
    "Stop",
    "SubagentStart",
    "SubagentStop",
    "PreCompact",
    "SessionStart",
    "SessionEnd",
];

/// The Claude event for a store event name. The store's names are
/// harness-neutral camelCase (`preToolUse`); Claude's are PascalCase. An
/// import from Claude settings may already be PascalCase; both map.
pub(super) fn claude_event(event: &str) -> Option<&'static str> {
    CLAUDE_HOOK_EVENTS
        .iter()
        .copied()
        .find(|known| known.eq_ignore_ascii_case(event.trim()))
}

/// Write the user-config hooks into the Mast settings JSON (D-102): one
/// matcher group per hook, appended to what `settings.hooks` already holds.
/// This runs before the command is built, so Mast's own PreCompact group
/// ([`PreCompact::apply`], autonomous runs only) lands after the user's
/// `PreCompact` groups; neither replaces the other. Claude runs them; Mast
/// runs no hook engine. A hook on an event Claude does not have is skipped
/// with a warning.
pub(super) fn apply_user_hooks(
    settings: &mut Map<String, Value>,
    hooks: &[crate::agent_tools::LaunchHook],
) {
    for hook in hooks {
        let Some(event) = claude_event(&hook.event) else {
            tracing::warn!(event = %hook.event, "user hook skipped: Claude Code has no such event");
            continue;
        };
        let mut handler = Map::new();
        handler.insert("type".into(), json!("command"));
        handler.insert("command".into(), json!(hook.command));
        if let Some(timeout) = hook.timeout_secs {
            handler.insert("timeout".into(), json!(timeout));
        }
        let mut group = Map::new();
        if let Some(matcher) = hook.matcher.as_deref().filter(|m| !m.is_empty()) {
            group.insert("matcher".into(), json!(matcher));
        }
        group.insert("hooks".into(), json!([handler]));
        push_hook(settings, event, Value::Object(group));
    }
}

#[cfg(test)]
mod user_hook_tests {
    use super::*;
    use crate::agent_tools::LaunchHook;

    fn hook(event: &str, matcher: Option<&str>) -> LaunchHook {
        LaunchHook {
            event: event.into(),
            matcher: matcher.map(str::to_owned),
            command: format!("echo {event}"),
            timeout_secs: None,
        }
    }

    #[test]
    fn user_config_passthrough_maps_neutral_events_and_skips_unknown_ones() {
        assert_eq!(claude_event("preToolUse"), Some("PreToolUse"));
        assert_eq!(claude_event("PostToolUse"), Some("PostToolUse"));
        assert_eq!(claude_event("sessionStart"), Some("SessionStart"));
        assert_eq!(claude_event("beforeShellExecution"), None);
        let mut settings = Map::new();
        apply_user_hooks(
            &mut settings,
            &[hook("preToolUse", Some("Bash")), hook("beforeShellExecution", None), hook("stop", Some(""))],
        );
        assert_eq!(
            Value::Object(settings),
            json!({"hooks": {
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo preToolUse"}]}],
                "Stop": [{"hooks": [{"type": "command", "command": "echo stop"}]}],
            }})
        );
    }

    #[test]
    fn user_config_passthrough_user_hooks_and_precompact_share_the_hooks_object() {
        let root = tempfile::tempdir().unwrap();
        let precompact = PreCompact::prepare(root.path(), 250_000).unwrap().unwrap();
        let mut settings = Map::new();
        apply_user_hooks(&mut settings, &[hook("preCompact", Some("manual")), hook("preToolUse", None)]);
        let mut cmd = Command::new("claude");
        precompact.apply(&mut cmd, &mut settings);
        let compact = &settings["hooks"]["PreCompact"];
        assert_eq!(compact.as_array().unwrap().len(), 2, "{compact}");
        assert_eq!(compact[0]["matcher"], "manual");
        assert_eq!(compact[1]["matcher"], "auto");
        assert_eq!(settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "echo preToolUse");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn script_is_private_for_the_lifetime_of_the_run() {
        let root = tempfile::tempdir().unwrap();
        let hook = PreCompact::prepare(root.path(), 250_000)
            .unwrap()
            .unwrap();
        let path = hook.dir.path().join("precompact.sh");
        assert_eq!(hook.dir.path().parent(), Some(root.path()));
        assert_eq!(
            hook.dir.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let output = std::process::Command::new("sh")
            .arg(&path)
            .output()
            .unwrap();
        assert!(output.status.success());
        let instructions = String::from_utf8(output.stdout).unwrap();
        assert!(instructions.chars().count() <= 2_000);
        assert!(instructions.contains("base SHA"));
        drop(hook);
        assert!(!path.exists());
    }
}
