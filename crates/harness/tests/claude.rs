//! ClaudeHarness integration tests against the fake CLI in
//! `tests/fixtures/fake-claude.sh` (no real `claude` binary involved).
//! A live smoke test against the real CLI lives at the bottom, `#[ignore]`d.

#![cfg(unix)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};

use mast_harness::{
    CancellationToken, ClaudeHarness, Harness, HarnessError, RunControls, SteerMessage,
};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, RunRequest, SandboxLevel, ToolCall, UserInputAnswer,
    UserInputQuestion,
};

fn fixture_path() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake-claude.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
    path
}

fn harness() -> ClaudeHarness {
    ClaudeHarness::new().with_executable(fixture_path())
}

fn request(prompt: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
        prompt: prompt.into(),
        harness: None,
        model: None,
        reasoning: None,
        model_options: serde_json::Map::new(),
        cwd: String::new(),
        sandbox: SandboxLevel::DangerFullAccess,
        auto_approve: true,
        attachments: Vec::new(),
        worktree: None,
        resume: None,
        fork_from: None,
        instructions: None,
    }
}

/// Controls whose `request_input` answers every question with `answer_label`.
fn controls(
    answer_label: &'static str,
) -> (RunControls, mpsc::Sender<SteerMessage>, CancellationToken) {
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let token = CancellationToken::new();
    let controls = RunControls {
        request_input: Box::new(move |questions| {
            let (tx, rx) = oneshot::channel();
            let answers: Vec<UserInputAnswer> = questions
                .iter()
                .map(|q| UserInputAnswer {
                    question_id: q.id.clone(),
                    labels: vec![answer_label.into()],
                })
                .collect();
            let _ = tx.send(answers);
            rx
        }),
        steering: steer_rx,
        interrupt: token.clone(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    (controls, steer_tx, token)
}

async fn run_to_end(
    harness: &ClaudeHarness,
    req: RunRequest,
    controls: RunControls,
) -> Vec<AgentEvent> {
    let stream = harness.run(req, controls).await.expect("run starts");
    tokio::time::timeout(
        Duration::from_secs(10),
        stream.map(|r| r.expect("stream event")).collect::<Vec<_>>(),
    )
    .await
    .expect("run finished in time")
}

#[tokio::test]
async fn context_profile_launch_merges_selected_mcp_and_preserves_interactive_argv() {
    use mast_proto::context_profile::{Capability, ContextProfile, SettingsSource};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("claude");
    std::fs::write(&exe, r#"#!/bin/sh
printf '%s\0' "$@" > argv
while [ "$#" -gt 0 ]; do
  if [ "$1" = --mcp-config ]; then
    if [ -f "$2" ]; then cp "$2" mcp.json || exit 1; fi
    shift
  fi
  shift
done
IFS= read -r first || exit 1
printf '%s\n' "$first" > first-prompt
printf '%s\n' '{"type":"result","subtype":"success","result":"ok"}'
"#).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let user_config = serde_json::json!({"mcpServers": {
        "notes": {"type":"stdio","command":"notes"},
        "excluded": {"type":"stdio","command":"excluded"},
        "mast-agent": {"type":"stdio","command":"wrong"}
    }});
    std::fs::write(dir.path().join(".claude.json"), user_config.to_string()).unwrap();
    let harness = ClaudeHarness::new()
        .with_executable(exe)
        .with_account_home(dir.path())
        .with_agent_tools_dir(dir.path().join("agent-tools"));
    let mut req = request("test profile");
    req.cwd = dir.path().to_string_lossy().into_owned();
    req.model = Some("claude-fable-5".into());
    let baseline = [
        "--print", "--input-format", "stream-json", "--output-format", "stream-json",
        "--verbose", "--include-partial-messages", "--thinking-display", "summarized",
        "--permission-prompt-tool", "stdio", "--model", "claude-fable-5", "--permission-mode",
        "bypassPermissions", "--dangerously-skip-permissions",
    ];
    let read_argv = || std::fs::read(dir.path().join("argv")).unwrap();
    let encode_argv = |args: &[&str]| {
        args.iter().flat_map(|arg| arg.bytes().chain([0])).collect::<Vec<_>>()
    };
    // Mast's own settings ride every non-title run (D-90, D-103); the JSON
    // is checked parsed and stood in for by `<settings>` in the argv.
    let mast_settings = serde_json::json!({
        "attribution": {"commit":"", "pr":""}, "autoMemoryEnabled": false,
    });
    let argv_with_settings = || {
        let argv = read_argv();
        let mut args: Vec<String> = std::str::from_utf8(argv.strip_suffix(&[0]).unwrap())
            .unwrap().split('\0').map(str::to_owned).collect();
        let at = args.iter().position(|arg| arg == "--settings").expect("--settings") + 1;
        let settings: serde_json::Value = serde_json::from_str(&args[at]).unwrap();
        args[at] = "<settings>".into();
        (args, settings)
    };
    let (interactive, _steer, _token) = controls("A");
    run_to_end(&harness, req.clone(), interactive).await;
    let (args, settings) = argv_with_settings();
    let mut expected_args: Vec<&str> = baseline.to_vec();
    expected_args.extend(["--settings", "<settings>", "--setting-sources", ""]);
    assert_eq!(args, expected_args);
    assert_eq!(settings, mast_settings);
    let first_prompt = serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": "test profile"},
        "parent_tool_use_id": null,
    });
    assert_eq!(
        std::fs::read_to_string(dir.path().join("first-prompt")).unwrap(),
        format!("{first_prompt}\n"),
    );
    assert!(!dir.path().join("mcp.json").exists());

    let (mut profiled, _steer, _token) = controls("A");
    profiled.context_profile = Some(ContextProfile {
        capabilities: Some(vec![Capability::Search, Capability::Mcp("notes".into()),
                                Capability::Mcp("mast-agent".into())]),
        servers: Some(vec!["user:notes".into(), "mast-agent".into()]),
        settings_sources: Some(vec![SettingsSource::User]),
        ..Default::default()
    });
    let mut tools = mast_harness::AgentToolsInjection {
        claude_isolated_worker: false,
        tool_policy: None,
        autonomous_leaf: false,
        keep_user_mast_servers: true,
        server_name: "mast-agent".into(),
        command: "/opt/mast/bin/mast".into(),
        args: vec!["mcp".into()],
        env: [("MAST_AGENT_TOKEN".into(), "private".into())].into(),
    };
    let events: Vec<_> = harness.run_with_agent_tools(req.clone(), profiled, tools.clone())
        .await.unwrap().collect().await;
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::Done {
        status: DoneStatus::Completed, ..
    }))), "{events:?}");
    // The profile's `settings_sources = [user]` no longer widens the run.
    let (args, settings) = argv_with_settings();
    assert_eq!(settings, mast_settings);
    let mut expected_args: Vec<&str> = baseline.to_vec();
    expected_args.extend([
        "--settings", "<settings>",
        "--tools", "Read,Grep,Glob,ToolSearch", "--no-chrome", "--setting-sources", "",
        "--strict-mcp-config", "--mcp-config",
    ]);
    let (path, args) = args.split_last().unwrap();
    assert_eq!(args, expected_args);
    assert!(std::path::Path::new(path).starts_with(dir.path().join("agent-tools")));
    assert!(!path.contains('\0'));
    let config: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("mcp.json")).unwrap(),
    ).unwrap();
    assert_eq!(config["mcpServers"]["notes"], user_config["mcpServers"]["notes"]);
    assert_eq!(config["mcpServers"]["mast-agent"]["command"], "/opt/mast/bin/mast");
    assert!(config["mcpServers"].get("excluded").is_none());

    let (title, _steer, _token) = controls("A");
    let _ = harness.run_title(req.clone(), title).await.unwrap().collect::<Vec<_>>().await;
    let mut title_argv = encode_argv(&baseline[..baseline.len() - 3]);
    title_argv.extend(encode_argv(&[
        "--permission-mode", "default", "--allow-dangerously-skip-permissions",
        "--system-prompt", mast_harness::TITLE_INSTRUCTIONS, "--tools", "",
        "--strict-mcp-config", "--mcp-config", r#"{"mcpServers":{}}"#,
        "--setting-sources", "",
    ]));
    assert_eq!(read_argv(), title_argv);

    tools.claude_isolated_worker = true;
    let (worker, _steer, _token) = controls("A");
    req.reasoning = Some(mast_proto::ReasoningLevel::Ultracode);
    let events: Vec<_> = harness.run_with_agent_tools(req.clone(), worker, tools.clone())
        .await.unwrap().collect().await;
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::Done {
        status: DoneStatus::Completed, ..
    }))), "{events:?}");
    let assert_worker_argv = |sources: &str, expected_settings: serde_json::Value| {
        let argv = read_argv();
        let args: Vec<_> = std::str::from_utf8(argv.strip_suffix(&[0]).unwrap())
            .unwrap().split('\0').collect();
        let value = |flag| {
            let mut values = args.windows(2).filter(|pair| pair[0] == flag).map(|pair| pair[1]);
            let value = values.next().unwrap();
            assert!(values.next().is_none());
            value
        };
        assert_eq!(value("--setting-sources"), sources);
        assert_eq!(serde_json::from_str::<serde_json::Value>(value("--settings")).unwrap(), expected_settings);
    };
    assert_worker_argv("", serde_json::json!({
        "attribution": {"commit":"", "pr":""}, "autoMemoryEnabled": false, "ultracode": true,
    }));
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::UsageDiagnostic { diagnostic })
        if diagnostic.category == "claude_launch_settings" && diagnostic.id == "user=off,memory=off"
    )), "{events:?}");

    let (mut worker, _steer, _token) = controls("A");
    worker.context_profile = Some(ContextProfile {
        settings_sources: Some(vec![SettingsSource::User]),
        memory_index: Some(true),
        ..Default::default()
    });
    let events: Vec<_> = harness.run_with_agent_tools(req.clone(), worker, tools.clone())
        .await.unwrap().collect().await;
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::Done {
        status: DoneStatus::Completed, ..
    }))), "{events:?}");
    // A profile asking for user settings and auto-memory cannot widen it.
    assert_worker_argv("", serde_json::json!({
        "attribution": {"commit":"", "pr":""}, "autoMemoryEnabled": false, "ultracode": true,
    }));

    tools.autonomous_leaf = true;
    req.model_options.insert("contextWindow".into(), "250k".into());
    let (worker, _steer, _token) = controls("A");
    let events: Vec<_> = harness.run_with_agent_tools(req, worker, tools)
        .await.unwrap().collect().await;
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::Done {
        status: DoneStatus::Completed, ..
    }))), "{events:?}");
    let argv = read_argv();
    let argv = std::str::from_utf8(&argv).unwrap().split('\0').collect::<Vec<_>>();
    let value = |flag| argv.windows(2).find(|pair| pair[0] == flag).unwrap()[1];
    assert_eq!(value("--model"), "claude-fable-5[1m]");
    assert_eq!(value("--autocompact"), "212500");
    let settings: serde_json::Value = serde_json::from_str(value("--settings")).unwrap();
    assert_eq!(settings["hooks"]["PreCompact"][0]["matcher"], "auto");
}

/// D-90 / D-103 canary: agents files and a memory note holding a unique
/// token, in the worktree and in the account home, never reach the launched
/// argv, env or first request; every non-title run carries the floor flags.
#[tokio::test]
async fn native_agent_files_claude_canary_never_reaches_the_launch() {
    use mast_proto::context_profile::{ContextProfile, SettingsSource};
    use std::os::unix::fs::PermissionsExt;

    const TOKEN: &str = "CANARY-T7-CLAUDE-9f3c";
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    let home = dir.path().join("account-home");
    std::fs::create_dir_all(worktree.join(".claude/rules")).unwrap();
    std::fs::write(worktree.join("CLAUDE.md"), format!("project {TOKEN}")).unwrap();
    std::fs::write(worktree.join("CLAUDE.local.md"), format!("local {TOKEN}")).unwrap();
    std::fs::write(worktree.join("AGENTS.md"), format!("agents {TOKEN}")).unwrap();
    std::fs::write(worktree.join(".claude/rules/canary.md"), format!("rule {TOKEN}")).unwrap();
    let memory = home.join("projects/canary/memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(home.join("CLAUDE.md"), format!("user {TOKEN}")).unwrap();
    std::fs::write(memory.join("MEMORY.md"), format!("- note {TOKEN}")).unwrap();
    std::fs::write(
        home.join("settings.json"),
        format!(r#"{{"env":{{"CANARY":"{TOKEN}"}},"autoMemoryEnabled":true}}"#),
    )
    .unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let exe = dir.path().join("claude");
    std::fs::write(&exe, format!(r#"#!/bin/sh
printf '%s\0' "$@" > '{out}/argv'
env > '{out}/env'
IFS= read -r first || exit 1
printf '%s\n' "$first" > '{out}/first'
printf '%s\n' '{{"type":"result","subtype":"success","result":"ok"}}'
"#, out = out.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let harness = ClaudeHarness::new()
        .with_executable(exe)
        .with_account_home(&home)
        .with_agent_tools_dir(dir.path().join("agent-tools"));
    let mut req = request("hello");
    req.cwd = worktree.to_string_lossy().into_owned();
    req.model = Some("claude-fable-5".into());

    let check = |label: &str| {
        let argv = std::fs::read(out.join("argv")).unwrap();
        let args: Vec<String> = std::str::from_utf8(argv.strip_suffix(&[0]).unwrap())
            .unwrap().split('\0').map(str::to_owned).collect();
        let env = std::fs::read_to_string(out.join("env")).unwrap();
        let first = std::fs::read_to_string(out.join("first")).unwrap();
        for (what, text) in [("argv", args.join(" ")), ("env", env.clone()), ("first request", first)] {
            assert!(!text.contains(TOKEN), "{label}: canary reached the {what}: {text}");
        }
        let value = |flag: &str| {
            let values: Vec<_> = args.windows(2).filter(|p| p[0] == flag).map(|p| p[1].clone()).collect();
            assert_eq!(values.len(), 1, "{label}: one {flag} in {args:?}");
            values[0].clone()
        };
        assert_eq!(value("--setting-sources"), "", "{label}");
        let settings: serde_json::Value = serde_json::from_str(&value("--settings")).unwrap();
        assert_eq!(settings["autoMemoryEnabled"], false, "{label}");
        assert_eq!(settings["attribution"], serde_json::json!({"commit":"", "pr":""}), "{label}");
        assert!(
            env.lines().any(|line| line == "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1"),
            "{label}: auto-memory env missing"
        );
    };

    let (plain, _steer, _token) = controls("A");
    run_to_end(&harness, req.clone(), plain).await;
    check("interactive");

    let tools = mast_harness::AgentToolsInjection {
        claude_isolated_worker: true,
        tool_policy: None,
        autonomous_leaf: false,
        keep_user_mast_servers: true,
        server_name: "mast-agent".into(),
        command: "/opt/mast/bin/mast".into(),
        args: vec!["mcp".into()],
        env: Default::default(),
    };
    let (mut worker, _steer, _token) = controls("A");
    worker.context_profile = Some(ContextProfile {
        settings_sources: Some(vec![SettingsSource::User, SettingsSource::Project, SettingsSource::Local]),
        memory_index: Some(true),
        ..Default::default()
    });
    let events: Vec<_> = harness.run_with_agent_tools(req.clone(), worker, tools)
        .await.unwrap().collect().await;
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::Done {
        status: DoneStatus::Completed, ..
    }))), "{events:?}");
    check("worker with a widening profile");
    assert!(!harness.reads_native_agent_files());
}

#[tokio::test]
async fn signed_out_cli_emits_actionable_authentication_error() {
    let (controls, _steer, _token) = controls("A");
    let events = run_to_end(&harness(), request("scenario:signed-out"), controls).await;
    assert!(events.iter().any(|event| matches!(event,
        AgentEvent::Error { message, .. } if message == "Authentication failed — sign in to Claude again."
    )), "events: {events:?}");
}

#[tokio::test]
async fn happy_path_normalizes_events_and_tags_subagents() {
    let (controls, _steer, _token) = controls("A");
    let events = run_to_end(&harness(), request("scenario:happy"), controls).await;

    // One SessionStarted despite the re-emitted init frame.
    let starts: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::SessionStarted {
                harness,
                model,
                tools,
                session_id,
                ..
            } => Some((harness, model, tools, session_id)),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 1, "init must be deduped: {events:?}");
    let (h, model, tools, session_id) = starts[0];
    assert_eq!(*h, HarnessId::ClaudeCode);
    assert_eq!(model, "claude-fable-5");
    assert_eq!(tools, &vec!["Bash".to_string(), "Read".to_string()]);
    assert_eq!(session_id, "sess-1");

    assert!(events.contains(&AgentEvent::ReasoningDelta {
        text: "pondering".into()
    }));
    assert!(events.contains(&AgentEvent::TextDelta {
        text: "Hello".into()
    }));

    // Subagent frames (parent_tool_use_id set) arrive TAGGED — never as bare
    // parent-feed events.
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::TextDelta { text } if text.contains("SUBAGENT")
        )),
        "subagent delta leaked into the parent feed: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCall { id, .. } | AgentEvent::ToolResult { id, .. } if id == "sub-tool"
        )),
        "subagent tool frames leaked into the parent feed: {events:?}"
    );
    assert!(events.contains(&AgentEvent::Subagent {
        parent_tool_use_id: "sub-1".into(),
        event: Box::new(AgentEvent::TextDelta {
            text: "SUBAGENT".into()
        }),
    }));
    assert!(events.contains(&AgentEvent::Subagent {
        parent_tool_use_id: "sub-1".into(),
        event: Box::new(AgentEvent::ToolCall {
            id: "sub-tool".into(),
            call: ToolCall::Exec {
                command: "echo sub".into()
            },
        }),
    }));
    assert!(events.contains(&AgentEvent::Subagent {
        parent_tool_use_id: "sub-1".into(),
        event: Box::new(AgentEvent::ToolResult {
            id: "sub-tool".into(),
            is_error: false,
            output: None,
            exit_code: None,
            diff: None,
        }),
    }));

    // Typed tool decoding: Bash -> Exec, mcp__server__tool -> Mcp.
    assert!(events.contains(&AgentEvent::ToolCall {
        id: "tool-1".into(),
        call: ToolCall::Exec {
            command: "ls -la".into()
        },
    }));
    assert!(events.contains(&AgentEvent::ToolCall {
        id: "tool-2".into(),
        call: ToolCall::Mcp {
            server: "linear".into(),
            tool: "search".into(),
            input: Some(serde_json::json!({"q": "bug"})),
        },
    }));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::AssistantMessageCompleted { .. }))
    );
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "tool-1".into(),
        is_error: false,
        output: None,
        exit_code: None,
        diff: None,
    }));
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "tool-2".into(),
        is_error: true,
        output: None,
        exit_code: None,
        diff: None,
    }));

    // Informational rate-limit frames stay quiet.
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));

    assert!(events.contains(&AgentEvent::Usage {
        input_tokens: 10,
        output_tokens: 20
    }));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Completed,
            result: Some("done!".into()),
            error: None,
            session_id: Some("sess-1".into()),
        })
    );
}

#[tokio::test]
async fn eager_done_forwards_wake_turn_as_second_done() {
    // The background-subagent shape (live-verified 2.1.228): result #1 is
    // eager — the run must NOT hold the turn for the subagent — and the wake
    // turn's frames flow through the SAME stream, settling with result #2.
    let (controls, _steer, _token) = controls("A");
    let events = run_to_end(&harness(), request("scenario:wake"), controls).await;

    let done_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, AgentEvent::Done { .. }).then_some(i))
        .collect();
    assert_eq!(
        done_positions.len(),
        2,
        "eager done + wake done: {events:?}"
    );

    // One SessionStarted total — the wake init is deduped.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::SessionStarted { .. }))
            .count(),
        1
    );

    // The subagent's interior streams tagged BETWEEN the two dones.
    let tagged_position = events
        .iter()
        .position(|e| {
            matches!(e, AgentEvent::Subagent { parent_tool_use_id, .. } if parent_tool_use_id == "toolu_agent")
        })
        .expect("tagged subagent traffic present");
    assert!(
        done_positions[0] < tagged_position && tagged_position < done_positions[1],
        "subagent interior must stream between the eager done and the wake done: {events:?}"
    );

    // The wake turn's own (untagged) output precedes the second done.
    let wake_text = events
        .iter()
        .position(|e| matches!(e, AgentEvent::TextDelta { text } if text == "subagent finished"))
        .expect("wake-turn delta present");
    assert!(done_positions[0] < wake_text && wake_text < done_positions[1]);

    // Both dones settle Completed with the same session id.
    for i in done_positions {
        assert!(matches!(
            &events[i],
            AgentEvent::Done {
                status: DoneStatus::Completed,
                session_id: Some(id),
                ..
            } if id == "sess-wake"
        ));
    }
}

#[tokio::test]
async fn ask_user_question_round_trips_through_the_control_channel() {
    // The questions must reach the ENGINE's input bridge (`request_input`) —
    // and the harness must NOT emit its own `InputRequested`/`InputResolved`
    // twins: the bridge owns that lifecycle (it mints the request id the
    // resolver is parked under; a harness-emitted copy folded an unanswerable
    // duplicate chip into the doc).
    let asked: Arc<Mutex<Vec<UserInputQuestion>>> = Arc::new(Mutex::new(Vec::new()));
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let _steer = steer_tx;
    let token = CancellationToken::new();
    let seen = asked.clone();
    let controls = RunControls {
        request_input: Box::new(move |questions| {
            seen.lock().unwrap().extend(questions.iter().cloned());
            let (tx, rx) = oneshot::channel();
            let answers: Vec<UserInputAnswer> = questions
                .iter()
                .map(|q| UserInputAnswer {
                    question_id: q.id.clone(),
                    labels: vec!["B".into()],
                })
                .collect();
            let _ = tx.send(answers);
            rx
        }),
        steering: steer_rx,
        interrupt: token.clone(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    let events = run_to_end(&harness(), request("scenario:askuser"), controls).await;

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].header, "Choice");
    assert_eq!(asked[0].question, "Pick one");
    assert_eq!(asked[0].options, vec!["A".to_string(), "B".to_string()]);
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::InputRequested { .. } | AgentEvent::InputResolved { .. }
        )),
        "harness must not emit input lifecycle events itself: {events:?}"
    );

    // "answered" proves both control round-trips: the plain Bash can_use_tool
    // was auto-allowed AND the answers reached the CLI as updatedInput.answers
    // keyed by question text.
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Completed,
            result: Some("answered".into()),
            error: None,
            session_id: Some("sess-ask".into()),
        })
    );
}

#[tokio::test]
async fn steering_lines_are_written_to_stdin_mid_run() {
    let (controls, steer, _token) = controls("A");
    steer
        .send(SteerMessage {
            prompt: "redirect please".into(),
            message_id: None,
        })
        .await
        .expect("steer queued");
    let events = run_to_end(&harness(), request("scenario:steer"), controls).await;

    let steered = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Steered {
                assistant_message_id,
                next_assistant_message_id,
            } => Some((
                assistant_message_id.clone(),
                next_assistant_message_id.clone(),
            )),
            _ => None,
        })
        .expect("Steered emitted");
    assert!(steered.0.is_some() && steered.1.is_some());
    assert_ne!(steered.0, steered.1);

    // The fake CLI echoes the steer line's content back as a delta.
    assert!(events.contains(&AgentEvent::TextDelta {
        text: "steered:redirect please".into()
    }));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            status: DoneStatus::Completed,
            ..
        })
    ));
}

#[tokio::test]
async fn interrupt_escalates_to_sigterm_and_ends_with_interrupted_done() {
    let harness = ClaudeHarness::new()
        .with_executable(fixture_path())
        .with_graces(Duration::from_millis(100), Duration::from_millis(500));
    let (controls, _steer, token) = controls("A");
    let mut stream = harness
        .run(request("scenario:interrupt"), controls)
        .await
        .expect("run starts");

    let events = tokio::time::timeout(Duration::from_secs(10), async move {
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("stream event");
            if matches!(ev, AgentEvent::SessionStarted { .. }) {
                token.cancel(); // interrupt as soon as the session is up
            }
            events.push(ev);
        }
        events
    })
    .await
    .expect("interrupt completed in time");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Interrupted,
            result: None,
            error: None,
            session_id: Some("sess-int".into()),
        })
    );
}

#[tokio::test]
async fn error_codes_map_to_readable_messages() {
    let (controls, _steer, _token) = controls("A");
    let events = run_to_end(&harness(), request("scenario:error"), controls).await;

    let errors: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "one error for the same usage limit: {errors:?}");
    assert!(
        errors.contains(
            &"Claude 5-hour limit reached — the turn was blocked. Try again after it resets."
        ),
        "rejected rate_limit_event not mapped: {errors:?}"
    );

    // Empty `errors` array on the result falls back to subtype wording.
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Errored,
            result: None,
            error: Some("The run hit the maximum number of turns.".into()),
            session_id: Some("sess-err".into()),
        })
    );
}

#[tokio::test]
async fn missing_binary_is_not_installed() {
    let harness = ClaudeHarness::new().with_executable("/nonexistent/claude-nowhere");
    let (controls, _steer, _token) = controls("A");
    let err = harness
        .run(request("scenario:happy"), controls)
        .await
        .err()
        .expect("spawn fails");
    assert!(matches!(err, HarnessError::NotInstalled(_)), "{err:?}");
}

#[tokio::test]
async fn a_live_approval_change_reaches_the_cli_as_a_permission_mode_request() {
    let dir = tempfile::tempdir().expect("tmp dir");
    let dir = dir.path();
    let seen = dir.join("seen.jsonl");
    let cli = dir.join("mode.sh");
    std::fs::write(
        &cli,
        format!(
            "#!/bin/sh\nread -r _first || exit 1\n\
             echo '{{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"m\",\"tools\":[],\"cwd\":\"/tmp\",\"session_id\":\"s\"}}'\n\
             read -r change || exit 1\n\
             echo \"$change\" > '{}'\n\
             echo '{{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"ok\",\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}},\"session_id\":\"s\"}}'\n",
            seen.display()
        ),
    )
    .expect("fake cli written");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (mut run_controls, _steer, _token) = controls("A");
    let (tx, rx) = tokio::sync::watch::channel(mast_harness::ApprovalPosture::default());
    run_controls.approval = Some(rx);
    let harness = ClaudeHarness::new().with_executable(&cli);
    let mut req = request("go");
    req.auto_approve = false;
    let stream = harness.run(req, run_controls).await.expect("run starts");
    tx.send(mast_harness::ApprovalPosture { auto_approve: true, rules: false }).unwrap();
    let events = tokio::time::timeout(
        Duration::from_secs(10),
        stream.map(|r| r.expect("stream event")).collect::<Vec<_>>(),
    )
    .await
    .expect("run finished in time");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })), "{events:?}");
    let line = std::fs::read_to_string(&seen).expect("cli saw the change");
    let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(frame["request"]["subtype"], "set_permission_mode");
    assert_eq!(frame["request"]["mode"], "bypassPermissions");
}

#[tokio::test]
async fn a_rules_mode_bash_approval_carries_the_runs_cwd() {
    let dir = tempfile::tempdir().expect("tmp dir");
    let cli = dir.path().join("ask.sh");
    std::fs::write(
        &cli,
        "#!/bin/sh\nread -r _first || exit 1\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"m\",\"tools\":[],\"cwd\":\"/tmp\",\"session_id\":\"s\"}'\n\
         echo '{\"type\":\"control_request\",\"request_id\":\"r1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"Bash\",\"input\":{\"command\":\"cargo test --offline\"}}}'\n\
         read -r _answer || exit 1\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"ok\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1},\"session_id\":\"s\"}'\n",
    )
    .expect("fake cli written");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let asked: Arc<Mutex<Vec<UserInputQuestion>>> = Arc::default();
    let (mut run_controls, _steer, _token) = controls("Yes");
    let sink = asked.clone();
    run_controls.request_input = Box::new(move |questions| {
        sink.lock().unwrap().extend(questions.iter().cloned());
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(questions.iter().map(|q| UserInputAnswer { question_id: q.id.clone(), labels: vec!["Yes".into()] }).collect());
        rx
    });
    let mut req = request("go");
    req.auto_approve = false;
    req.approval_rules = true;
    let work = tempfile::tempdir().expect("work dir");
    let work_path = work.path().to_string_lossy().into_owned();
    req.cwd = work_path.clone();
    let events = run_to_end(&ClaudeHarness::new().with_executable(&cli), req, run_controls).await;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })), "{events:?}");
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].header, "Approve command");
    let details = asked[0].command_approval.as_ref().expect("command details");
    assert_eq!(details.cwd.as_deref(), Some(work_path.as_str()));
    assert_eq!(details.command, serde_json::json!("cargo test --offline"));
}

#[tokio::test]
async fn captured_live_background_subagent_frames_replay_correctly() {
    // Frames captured VERBATIM from claude 2.1.228 (2026-08-17): a turn that
    // spawns a background Agent subagent — eager result while it runs, tagged
    // subagent traffic, then the wake turn (second init, same session id,
    // second result). Replayed through the fake-CLI transport so the whole
    // driver path (wire parse → normalize → run loop) is exercised, not just
    // the normalizer.
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("claude")
        .join("live-2.1.228-background-subagent.jsonl");
    let script = std::fs::read_to_string(&fixture).expect("fixture readable");
    // A one-off cat-style fake CLI: reads the prompt line, plays the capture.
    // The capture contains one can_use_tool control_request; the driver
    // auto-allows it on stdin, which this replayer ignores.
    let dir = std::env::temp_dir().join(format!("claude-replay-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let frames = dir.join("frames.jsonl");
    std::fs::write(&frames, &script).expect("frames written");
    let cli = dir.join("replay.sh");
    std::fs::write(
        &cli,
        format!(
            "#!/bin/sh\nread -r _first || exit 1\ncat '{}'\n",
            frames.display()
        ),
    )
    .expect("replayer written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let harness = ClaudeHarness::new().with_executable(&cli);
    let (controls, _steer, _token) = controls("A");
    let events = run_to_end(&harness, request("replay"), controls).await;

    // One SessionStarted (the wake init dedupes), two Dones (eager + wake).
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::SessionStarted { .. }))
            .count(),
        1,
        "{events:?}"
    );
    let dones: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, AgentEvent::Done { .. }).then_some(i))
        .collect();
    assert_eq!(dones.len(), 2, "eager done + wake done: {events:?}");

    // The parent-feed Agent spawn is a plain tool call; the subagent's own
    // Bash call arrives tagged with the spawning tool-use id, between the
    // two dones, and never as a bare parent event.
    let spawn_id = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolCall { id, call } => match call {
                ToolCall::Unknown { name, .. } if name.starts_with("Agent") => Some(id.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("Agent spawn tool call in the parent feed");
    // The synthesized opening user message rides WITH the spawn (before the
    // eager done); the child's own interior streams between the two dones.
    let opening: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            matches!(
                e,
                AgentEvent::Subagent { parent_tool_use_id, event }
                    if *parent_tool_use_id == spawn_id
                        && matches!(event.as_ref(), AgentEvent::UserMessage { .. })
            )
            .then_some(i)
        })
        .collect();
    assert_eq!(opening.len(), 1, "one seeded opening prompt: {events:?}");
    assert!(opening[0] < dones[0], "opening rides with the spawn");
    let tagged: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            matches!(
                e,
                AgentEvent::Subagent { parent_tool_use_id, event }
                    if *parent_tool_use_id == spawn_id
                        && !matches!(event.as_ref(), AgentEvent::UserMessage { .. })
            )
            .then_some(i)
        })
        .collect();
    assert!(!tagged.is_empty(), "tagged subagent traffic: {events:?}");
    assert!(
        tagged.iter().all(|i| dones[0] < *i && *i < dones[1]),
        "subagent interior streams between the eager and wake dones"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Subagent { event, .. }
                if matches!(event.as_ref(), AgentEvent::ToolCall { call: ToolCall::Exec { .. }, .. })
        )),
        "subagent Bash call arrives tagged: {events:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Live smoke against the REAL claude CLI (2.1.x, must be installed + authed):
/// one trivial turn through the stdio permission channel, ending on the
/// result frame. `cargo test -p mast-harness --test claude -- --ignored`.
#[tokio::test]
#[ignore = "spawns the real claude CLI; needs install + auth + network"]
async fn live_real_cli_single_turn() {
    let harness = ClaudeHarness::new();
    let mut req = request("Reply with exactly the word: pong");
    req.model = Some("haiku".into());
    req.cwd = std::env::temp_dir().display().to_string();
    req.auto_approve = false; // exercise --permission-prompt-tool stdio
    let (controls, _steer, _token) = controls("A");
    let mut stream = harness.run(req, controls).await.expect("run starts");
    // The session PARKS after the turn (steering mailbox still open, the CLI
    // waits for more stdin) — collect up to the first Done, not stream end.
    let events = tokio::time::timeout(Duration::from_secs(120), async {
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("stream event");
            let done = matches!(ev, AgentEvent::Done { .. });
            events.push(ev);
            if done {
                break;
            }
        }
        events
    })
    .await
    .expect("live turn finished in time");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::SessionStarted { .. })),
        "{events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            status: DoneStatus::Completed,
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// Slash-command discovery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn commands_come_from_the_initialize_control_request() {
    let h = harness();
    let commands = h.commands("").await.expect("discovery succeeds");
    assert_eq!(
        commands.len(),
        3,
        "nameless entries are dropped: {commands:?}"
    );
    assert_eq!(commands[0].name, "review");
    assert_eq!(commands[0].description, "Review a pull request");
    assert_eq!(commands[0].input_hint.as_deref(), Some("[pr number]"));
    assert_eq!(commands[1].name, "compact");
    assert_eq!(commands[1].input_hint, None, "empty hint reads as None");
    assert_eq!(commands[2].name, "cwd-marker");

    // Cached: the second call reuses the first probe's result (the fake has
    // exited; a re-probe against a dead binary path would still work here,
    // but object identity of the cached list is the cheap assertion).
    let again = h.commands("").await.expect("cache hit");
    assert_eq!(again, commands);
}

/// Pins the fix: discovery must run in the CALLING CHAT'S cwd (project-scoped
/// `.claude/commands`/skills live there), not the engine's own inherited
/// directory. The fake CLI's "cwd-marker" command carries its OWN `pwd`, so
/// this exercises the real spawn-args seam (`ClaudeHarness::probe_initialize`
/// setting `Command::current_dir`), not just a mocked request struct.
#[tokio::test]
async fn commands_discover_in_the_given_cwd() {
    let h = harness();
    let dir = tempfile::tempdir().unwrap();
    let want = dir.path().canonicalize().unwrap();

    let commands = h
        .commands(dir.path().to_str().unwrap())
        .await
        .expect("discovery succeeds");
    let marker = commands
        .iter()
        .find(|c| c.name == "cwd-marker")
        .expect("fake CLI reports its own cwd");
    assert_eq!(PathBuf::from(&marker.description), want);
}

/// Two chats in different repos/worktrees must each see their OWN commands:
/// the engine-side cache is keyed by cwd (see `discovery::CommandsCache`),
/// not just by credentials/binary, so probing one cwd never shadows another.
#[tokio::test]
async fn commands_cache_does_not_mix_up_different_cwds() {
    let h = harness();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();

    let marker_for = |commands: &[mast_proto::SlashCommand]| {
        commands
            .iter()
            .find(|c| c.name == "cwd-marker")
            .unwrap()
            .description
            .clone()
    };

    let a = h.commands(dir_a.path().to_str().unwrap()).await.unwrap();
    let b = h.commands(dir_b.path().to_str().unwrap()).await.unwrap();
    assert_ne!(marker_for(&a), marker_for(&b));

    // Re-fetching dir_a's (cached) commands still reports dir_a, not the
    // most-recently-probed dir_b.
    let a_again = h.commands(dir_a.path().to_str().unwrap()).await.unwrap();
    assert_eq!(marker_for(&a_again), marker_for(&a));
}

/// Live smoke against the real CLI: `cargo test -p mast-harness --test
/// claude -- --ignored live_commands`. No model turn, no API cost.
#[tokio::test]
#[ignore]
async fn live_commands_discovery() {
    let h = ClaudeHarness::new();
    let commands = h.commands("").await.expect("live discovery");
    assert!(!commands.is_empty());
    eprintln!("{} commands, first: {:?}", commands.len(), commands.first());
}

#[tokio::test]
async fn title_run_disables_tools_and_denies_unexpected_permissions() {
    let (controls, _steer, token) = controls("Yes");
    let mut stream = harness()
        .run_title(request("scenario:title"), controls)
        .await
        .unwrap();
    let events = tokio::time::timeout(Duration::from_secs(10), async {
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            let done = matches!(event, AgentEvent::Done { .. });
            events.push(event);
            if done {
                break;
            }
        }
        events
    })
    .await
    .unwrap();
    token.cancel();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { text } if text == "Fix Login Flow")),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            }
        )),
        "{events:?}"
    );
}

/// A `read-only` run (even with auto-approve on) reaches the CLI with the
/// mutating tools denied and no bypass flag; the fixture exits non-zero
/// otherwise, so a completed run proves the restricted spawn.
#[tokio::test]
async fn read_only_run_spawns_with_denied_tools_and_no_bypass() {
    let (controls, _steer, token) = controls("Yes");
    let mut req = request("scenario:readonly");
    req.sandbox = SandboxLevel::ReadOnly;
    req.auto_approve = true;
    let mut stream = harness().run(req, controls).await.unwrap();
    let events = tokio::time::timeout(Duration::from_secs(10), async {
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            let done = matches!(event, AgentEvent::Done { .. });
            events.push(event);
            if done {
                break;
            }
        }
        events
    })
    .await
    .unwrap();
    token.cancel();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { text } if text == "restricted")),
        "{events:?}"
    );
}

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;

/// A Mast-launched run leaves the user's own `mast mcp` servers out (any
/// scope, matched by command), keeps every other server, and never writes the
/// user's `.claude.json`; `keep_user_mast_servers` puts them back.
#[tokio::test]
async fn user_mast_mcp_servers_are_denied_for_mast_runs_unless_kept() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("claude");
    std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\0' \"$@\" > argv\nIFS= read -r first || exit 1\n\
printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"ok\"}'\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let cwd = dir.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd_text = cwd.to_string_lossy().into_owned();
    let user_config = serde_json::json!({
        "mcpServers": {
            "mast-local": {"type":"stdio","command":"/home/u/.local/bin/mast","args":["mcp"]},
            "mast-desktop": {"type":"stdio","command":"/home/u/.local/bin/mast","args":["mcp","--peer","desktop"]},
            "notes": {"type":"stdio","command":"notes"}
        },
        "projects": {cwd_text.clone(): {"mcpServers": {
            "here": {"type":"stdio","command":"mast","args":["mcp"]}
        }}}
    });
    let user_text = user_config.to_string();
    std::fs::write(dir.path().join(".claude.json"), &user_text).unwrap();
    std::fs::write(cwd.join(".mcp.json"), serde_json::json!({"mcpServers": {
        "team": {"command":"./tools/mast","args":["mcp"]},
        "db": {"command":"pg-mcp"}
    }}).to_string()).unwrap();
    let harness = ClaudeHarness::new()
        .with_executable(exe)
        .with_account_home(dir.path())
        .with_agent_tools_dir(dir.path().join("agent-tools"));
    let mut req = request("hello");
    req.cwd = cwd_text;
    let mut tools = mast_harness::AgentToolsInjection {
        claude_isolated_worker: false,
        tool_policy: None,
        autonomous_leaf: false,
        keep_user_mast_servers: false,
        server_name: "mast-agent".into(),
        command: "/home/u/.local/bin/mast".into(),
        args: vec!["mcp".into()],
        env: [("MAST_AGENT_TOKEN".into(), "private".into())].into(),
    };
    let argv = || {
        let bytes = std::fs::read(cwd.join("argv")).unwrap();
        String::from_utf8(bytes).unwrap().trim_end_matches('\0').split('\0').map(str::to_owned).collect::<Vec<_>>()
    };
    let settings = |args: &[String]| {
        args.windows(2)
            .find(|pair| pair[0] == "--settings")
            .map(|pair| serde_json::from_str::<serde_json::Value>(&pair[1]).unwrap())
    };

    let (run, _steer, _token) = controls("A");
    let events: Vec<_> = harness.run_with_agent_tools(req.clone(), run, tools.clone())
        .await.unwrap().collect().await;
    assert!(events.iter().any(|event| matches!(event, Ok(AgentEvent::Done {
        status: DoneStatus::Completed, ..
    }))), "{events:?}");
    let args = argv();
    assert!(args.iter().any(|arg| arg == "--mcp-config"), "{args:?}");
    assert!(!args.iter().any(|arg| arg == "--strict-mcp-config"), "{args:?}");
    assert_eq!(
        settings(&args).expect("--settings")["deniedMcpServers"],
        serde_json::json!([
            {"serverName": "here"}, {"serverName": "mast-desktop"},
            {"serverName": "mast-local"}, {"serverName": "team"},
        ]),
    );
    assert_eq!(std::fs::read_to_string(dir.path().join(".claude.json")).unwrap(), user_text);

    tools.keep_user_mast_servers = true;
    let (run, _steer, _token) = controls("A");
    let _ = harness.run_with_agent_tools(req.clone(), run, tools.clone())
        .await.unwrap().collect::<Vec<_>>().await;
    let args = argv();
    assert!(args.iter().any(|arg| arg == "--mcp-config"), "{args:?}");
    assert!(settings(&args).is_none_or(|s| s.get("deniedMcpServers").is_none()), "{args:?}");

    // Without the injected server (a plain interactive run) nothing is denied.
    let (run, _steer, _token) = controls("A");
    run_to_end(&harness, req, run).await;
    let args = argv();
    assert!(settings(&args).is_none_or(|s| s.get("deniedMcpServers").is_none()), "{args:?}");
}
