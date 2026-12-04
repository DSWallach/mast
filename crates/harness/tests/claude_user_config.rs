//! User-config skills and hooks passthrough to Claude Code (T8, D-102),
//! against `tests/fixtures/fake-claude-user-config.py`, which loads skills
//! and hooks by the rules measured on the real CLI (2.1.336). Every test here
//! is selected by `-E 'test(user_config_passthrough)'`.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};

use mast_harness::agent_tools::{LaunchHook, LaunchSkill, LaunchSkillFile, UserConfigLaunch};
use mast_harness::{AgentToolsInjection, CancellationToken, ClaudeHarness, Harness, RunControls};
use mast_proto::{AgentEvent, DoneStatus, RunRequest, SandboxLevel};
use serde_json::Value;

fn fixture() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake-claude-user-config.py");
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    path
}

fn request(cwd: &Path) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None,
        scheduled_notion_writes: None,
        approval_rules: false,
        prompt: "go".into(),
        harness: None,
        model: Some("claude-fable-5".into()),
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: cwd.to_string_lossy().into_owned(),
        sandbox: SandboxLevel::DangerFullAccess,
        auto_approve: true,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

/// Controls for one run, and the steering sender that must outlive it.
fn controls(user_config: UserConfigLaunch) -> (RunControls, mpsc::Sender<mast_harness::SteerMessage>) {
    let (steer_tx, steer_rx) = mpsc::channel(1);
    let controls = RunControls {
        request_input: Box::new(|_| oneshot::channel::<Vec<mast_proto::UserInputAnswer>>().1),
        steering: steer_rx,
        interrupt: CancellationToken::new(),
        context_profile: None,
        approval: None,
        user_config,
    };
    (controls, steer_tx)
}

fn tools() -> AgentToolsInjection {
    AgentToolsInjection {
        claude_isolated_worker: false,
        tool_policy: None,
        autonomous_leaf: false,
        keep_user_mast_servers: true,
        server_name: "mast-agent".into(),
        command: "/opt/mast/bin/mast".into(),
        args: vec!["mcp".into()],
        env: [("MAST_AGENT_TOKEN".into(), "private".into())].into(),
    }
}

fn skill(name: &str, body: &str) -> LaunchSkill {
    LaunchSkill {
        name: name.into(),
        files: vec![
            LaunchSkillFile {
                path: "SKILL.md".into(),
                content: format!("---\nname: {name}\ndescription: test\n---\n{body}\n"),
                executable: false,
            },
            LaunchSkillFile {
                path: "scripts/run.sh".into(),
                content: "#!/bin/sh\necho run\n".into(),
                executable: true,
            },
        ],
    }
}

fn pre_tool_use(marker: &Path) -> LaunchHook {
    LaunchHook {
        event: "preToolUse".into(),
        matcher: Some("Bash".into()),
        command: format!("echo store >> '{}'", marker.display()),
        timeout_secs: Some(10),
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    harness: ClaudeHarness,
}

impl Fixture {
    /// A Claude config home (the `~/.claude` of the run) that already has a
    /// skill and a PreToolUse hook under the same names as the store's.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home").join(".claude");
        let home_skill = home.join("skills").join("release-notes");
        std::fs::create_dir_all(&home_skill).unwrap();
        std::fs::write(home_skill.join("SKILL.md"), "---\nname: release-notes\n---\nHOME VERSION\n").unwrap();
        let home_hooks = serde_json::json!({"hooks": {"PreToolUse": [{
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": format!("echo home >> '{}'", dir.path().join("home-hook").display())}]
        }]}});
        std::fs::write(home.join("settings.json"), home_hooks.to_string()).unwrap();
        let harness = ClaudeHarness::new()
            .with_executable(fixture())
            .with_account_home(&home)
            .with_agent_tools_dir(dir.path().join("agent-tools"));
        Self { dir, harness }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    async fn run(&self, user_config: UserConfigLaunch) -> Value {
        self.run_with(user_config, true).await
    }

    /// One run; `agent_tools: false` is a plain launch with no agent-tool
    /// injection (a projectless chat, or no IPC port).
    async fn run_with(&self, user_config: UserConfigLaunch, agent_tools: bool) -> Value {
        let _ = std::fs::remove_file(self.path("user-config-report.json"));
        let (controls, _steer) = controls(user_config);
        let started = if agent_tools {
            self.harness.run_with_agent_tools(request(self.dir.path()), controls, tools()).await
        } else {
            self.harness.run(request(self.dir.path()), controls).await
        };
        let stream = started.expect("run starts");
        let events: Vec<_> = tokio::time::timeout(Duration::from_secs(20), stream.collect::<Vec<_>>())
            .await
            .expect("run finished in time");
        assert!(
            events.iter().any(|event| matches!(event, Ok(AgentEvent::Done { status: DoneStatus::Completed, .. }))),
            "{events:?}"
        );
        serde_json::from_slice(&std::fs::read(self.path("user-config-report.json")).unwrap()).unwrap()
    }
}

#[tokio::test]
async fn user_config_passthrough_store_skill_and_hook_take_effect_and_home_ones_do_not() {
    let fx = Fixture::new();
    let launch = UserConfigLaunch {
        skills: vec![skill("release-notes", "STORE VERSION")],
        hooks: vec![pre_tool_use(&fx.path("store-hook"))],
    };
    let report = fx.run(launch.clone()).await;

    // Only the store's skill loaded, from the Mast plugin; the home's
    // same-named skill did not.
    let skills = report["skills"].as_object().unwrap();
    assert_eq!(skills.keys().collect::<Vec<_>>(), ["mast:release-notes"]);
    assert!(skills["mast:release-notes"].as_str().unwrap().contains("STORE VERSION"));
    // The store's PreToolUse hook ran; the home's did not.
    assert_eq!(std::fs::read_to_string(fx.path("store-hook")).unwrap(), "store\n");
    assert!(!fx.path("home-hook").exists());
    assert_eq!(report["sources"], serde_json::json!([]));
    assert_eq!(
        report["settings"]["hooks"],
        serde_json::json!({"PreToolUse": [{
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": launch.hooks[0].command, "timeout": 10}]
        }]})
    );
    // Mast's own settings are still there beside the hooks.
    assert_eq!(report["settings"]["autoMemoryEnabled"], false);

    // The plugin lives in the Mast-owned directory, keeps the executable bit,
    // and is private.
    let root = fx.path("agent-tools").join("user-skills");
    let homes: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.path()).collect();
    assert_eq!(homes.len(), 1, "one directory per account home");
    let sets: Vec<_> = std::fs::read_dir(&homes[0]).unwrap().flatten().map(|e| e.path()).collect();
    assert_eq!(sets.len(), 1, "one content-addressed set");
    let script = sets[0].join("skills/release-notes/scripts/run.sh");
    assert_eq!(script.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(homes[0].metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert!(!fx.path("home").join(".claude").join("plugins").exists(), "nothing written into the home");
}

#[tokio::test]
async fn user_config_passthrough_reaches_a_launch_without_agent_tools() {
    let fx = Fixture::new();
    let launch = UserConfigLaunch {
        skills: vec![skill("release-notes", "STORE VERSION")],
        hooks: vec![pre_tool_use(&fx.path("store-hook"))],
    };
    let report = fx.run_with(launch, false).await;
    let skills = report["skills"].as_object().unwrap();
    assert_eq!(skills.keys().collect::<Vec<_>>(), ["mast:release-notes"]);
    assert_eq!(std::fs::read_to_string(fx.path("store-hook")).unwrap(), "store\n");
    assert!(!fx.path("home-hook").exists());
    assert_eq!(report["sources"], serde_json::json!([]));
}

#[tokio::test]
async fn user_config_passthrough_skills_dir_is_rewritten_only_on_change() {
    use std::os::unix::fs::MetadataExt;
    let fx = Fixture::new();
    let first = UserConfigLaunch { skills: vec![skill("release-notes", "ONE")], hooks: vec![] };
    fx.run(first.clone()).await;
    let set_dir = |fx: &Fixture| -> Vec<PathBuf> {
        let root = fx.path("agent-tools").join("user-skills");
        let home = std::fs::read_dir(&root).unwrap().flatten().next().unwrap().path();
        let mut sets: Vec<_> = std::fs::read_dir(home).unwrap().flatten().map(|e| e.path()).collect();
        sets.sort();
        sets
    };
    let before = set_dir(&fx);
    let skill_md = before[0].join("skills/release-notes/SKILL.md");
    let ino = skill_md.metadata().unwrap().ino();
    fx.run(first).await;
    assert_eq!(set_dir(&fx), before);
    assert_eq!(skill_md.metadata().unwrap().ino(), ino, "same set: the file is not rewritten");

    let report = fx
        .run(UserConfigLaunch { skills: vec![skill("release-notes", "TWO")], hooks: vec![] })
        .await;
    assert!(report["skills"]["mast:release-notes"].as_str().unwrap().contains("TWO"));
    assert_eq!(set_dir(&fx).len(), 2, "a changed set gets its own directory");
}

#[tokio::test]
async fn user_config_passthrough_disabled_hook_leaves_the_next_launch_settings() {
    let fx = Fixture::new();
    let with_hook = UserConfigLaunch { skills: vec![], hooks: vec![pre_tool_use(&fx.path("store-hook"))] };
    let report = fx.run(with_hook).await;
    assert!(report["settings"]["hooks"]["PreToolUse"].is_array());

    // The engine drops a disabled hook from the launch (see
    // `user_config_delivery`); the next settings JSON has no hooks at all.
    let report = fx.run(UserConfigLaunch::default()).await;
    assert!(report["settings"].get("hooks").is_none(), "{report}");
    assert!(report["skills"].as_object().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(fx.path("store-hook")).unwrap(), "store\n");
}
