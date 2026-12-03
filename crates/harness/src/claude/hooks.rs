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
        settings.insert(
            "hooks".into(),
            json!({ "PreCompact": [{
                "matcher": "auto",
                "hooks": [{ "type": "command", "command": "sh \"$MAST_CLAUDE_PRECOMPACT_SCRIPT\"" }]
            }] }),
        );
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
