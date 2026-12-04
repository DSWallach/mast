//! CodexHarness integration tests against the fake app server in
//! `tests/fixtures/fake-codex.sh` (no real `codex` binary involved).

#![cfg(unix)]

#![allow(clippy::disallowed_methods)] // spawn sites here are tests/build scripts (post-mortem P3)
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};

use mast_harness::{
    CancellationToken, CodexHarness, Harness, HarnessError, RunControls, SteerMessage,
};
use mast_proto::{
    AgentEvent, DoneStatus, HarnessId, ReasoningLevel, RunRequest, SandboxLevel, TodoItem,
    ToolCall, UserInputAnswer, UserInputQuestion,
};

fn fixture_path() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake-codex.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
    path
}

fn harness() -> CodexHarness {
    CodexHarness::new().with_executable(fixture_path())
}

fn request(prompt: &str) -> RunRequest {
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: false,
        prompt: prompt.into(),
        harness: None,
        model: Some("gpt-5.6-sol".into()),
        reasoning: Some(ReasoningLevel::Ultra),
        model_options: serde_json::Map::new(),
        cwd: String::new(),
        sandbox: SandboxLevel::WorkspaceWrite,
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
    harness: &CodexHarness,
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
async fn context_profile_launch_disables_runtime_mcp_and_preserves_interactive_params() {
    use mast_proto::context_profile::ContextProfile;

    for (scenario, profile) in [
        ("scenario:context-profile-interactive", None),
        ("scenario:context-profile-empty", Some(ContextProfile {
            servers: Some(vec![]),
            ..Default::default()
        })),
    ] {
        let (mut controls, _steer, _token) = controls("Yes");
        let restricted = profile.is_some();
        controls.context_profile = profile;
        let mut req = request(scenario);
        req.sandbox = SandboxLevel::DangerFullAccess;
        let events = run_to_end(&harness(), req, controls).await;
        let deltas: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        }).collect();
        let [wire, first_turn] = deltas.as_slice() else {
            panic!("{scenario}: {events:?}");
        };
        if restricted {
            let wire: serde_json::Value = serde_json::from_str(wire).unwrap();
            let config = &wire["params"]["config"];
            assert_eq!(config["features.apps"], false);
            assert_eq!(config["features.plugins"], false);
            assert_eq!(config["mcp_servers.test.enabled"], false);
        } else {
            let baseline = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "thread/start",
                "params": {
                    "config": {"project_doc_max_bytes": 0, "features.memories": false},
                    "cwd": "",
                    "approvalPolicy": "never",
                    "sandbox": "danger-full-access",
                    "model": "gpt-5.6-sol"
                }
            });
            let wire: serde_json::Value = serde_json::from_str(wire).unwrap();
            assert_eq!(wire, baseline);
            let first_turn: serde_json::Value = serde_json::from_str(first_turn).unwrap();
            assert_eq!(first_turn["method"], "turn/start");
            assert_eq!(first_turn["params"]["input"], serde_json::json!([
                {"type": "text", "text": "scenario:context-profile-interactive"}
            ]));
        }
    }
}

/// D-90 / D-103 canary: an `AGENTS.md` in the worktree and agents files and a
/// memory note in the account home never reach the launched argv, env or the
/// first requests; the thread carries the no-project-doc, no-memories floor.
#[tokio::test]
async fn native_agent_files_codex_canary_never_reaches_the_launch() {
    use mast_proto::context_profile::ContextProfile;

    const TOKEN: &str = "CANARY-T7-CODEX-5b1e";
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().join("worktree");
    let home = dir.path().join("codex-home");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::create_dir_all(home.join("memories")).unwrap();
    // A home that has run Codex before already has `sessions/`; the shadow
    // links it, so the new rollout lands in the real home.
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(worktree.join("AGENTS.md"), format!("project {TOKEN}")).unwrap();
    std::fs::write(worktree.join("AGENTS.override.md"), format!("override {TOKEN}")).unwrap();
    std::fs::write(home.join("AGENTS.md"), format!("home {TOKEN}")).unwrap();
    std::fs::write(home.join("AGENTS.override.md"), format!("home override {TOKEN}")).unwrap();
    std::fs::write(home.join("memories/note.md"), format!("memory {TOKEN}")).unwrap();
    std::fs::write(home.join("auth.json"), "{\"auth\":\"kept\"}").unwrap();
    let shadows = dir.path().join("shadows");
    let harness = CodexHarness::new()
        .with_executable(fixture_path())
        .with_account_home(&home)
        .with_shadow_home_root(&shadows);
    let mut req = request("scenario:native-agent-files");
    req.cwd = worktree.to_string_lossy().into_owned();
    req.sandbox = SandboxLevel::DangerFullAccess;
    let (mut controls, _steer, _token) = controls("Yes");
    controls.context_profile = Some(ContextProfile {
        memory_index: Some(true),
        ..Default::default()
    });
    let events = run_to_end(&harness, req, controls).await;
    assert!(events.iter().any(|event| matches!(event, AgentEvent::Done { .. })), "{events:?}");
    let argv = std::fs::read(worktree.join(".canary-argv")).unwrap();
    let env = std::fs::read_to_string(worktree.join(".canary-env")).unwrap();
    let wire = std::fs::read_to_string(worktree.join(".canary-wire")).unwrap();
    for (what, text) in [("argv", String::from_utf8_lossy(&argv).into_owned()), ("env", env.clone()), ("wire", wire.clone())] {
        assert!(!text.contains(TOKEN), "canary reached the {what}: {text}");
    }
    let thread: serde_json::Value = serde_json::from_str(wire.lines().next().unwrap()).unwrap();
    assert_eq!(thread["params"]["config"]["project_doc_max_bytes"], 0);
    assert_eq!(thread["params"]["config"]["features.memories"], false);
    assert!(!mast_harness::Harness::reads_native_agent_files(&harness));

    // The home agents files: Codex ran in a Mast shadow home without them, so
    // nothing reached the model's instructions, while auth was read and the
    // rollout written through to the real home, which is otherwise untouched.
    let instructions = std::fs::read_to_string(worktree.join(".canary-instructions")).unwrap();
    assert_eq!(instructions, "", "the home agents file reached the model");
    let codex_home = env
        .lines()
        .find_map(|line| line.strip_prefix("CODEX_HOME="))
        .expect("CODEX_HOME is set");
    assert!(PathBuf::from(codex_home).starts_with(&shadows), "{codex_home}");
    assert_eq!(std::fs::read_to_string(worktree.join(".canary-auth")).unwrap(), "{\"auth\":\"kept\"}");
    assert!(home.join("sessions/rollout-th-1.jsonl").is_file(), "the rollout stays in the real home");
    assert_eq!(std::fs::read_to_string(home.join("AGENTS.md")).unwrap(), format!("home {TOKEN}"));
    assert_eq!(
        std::fs::read_to_string(home.join("AGENTS.override.md")).unwrap(),
        format!("home override {TOKEN}")
    );
}

/// D-90: a thread whose rollout lives in the real account home resumes
/// through the shadow home, and the next run reuses that shadow.
#[tokio::test]
async fn native_agent_files_codex_resume_through_the_shadow_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("codex-home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(home.join("AGENTS.md"), "home rules").unwrap();
    std::fs::write(home.join("sessions/rollout-shadow-resume.jsonl"), "{}").unwrap();
    let shadows = dir.path().join("shadows");
    let harness = CodexHarness::new()
        .with_executable(fixture_path())
        .with_account_home(&home)
        .with_shadow_home_root(&shadows);
    for round in 0..2 {
        let mut req = request("scenario:resumed");
        req.resume = Some("shadow-resume".into());
        let (controls, _steer, _token) = controls("Yes");
        let events = run_to_end(&harness, req, controls).await;
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::SessionStarted { session_id, .. } if session_id == "th-resumed"
            )),
            "round {round}: resumed thread expected: {events:?}"
        );
        let made = std::fs::read_dir(&shadows).unwrap().count();
        assert_eq!(made, 1, "one shadow per real home");
    }

    // Without a shadow (no agents file, none made yet) the real home is used.
    let plain = dir.path().join("plain-home");
    std::fs::create_dir_all(plain.join("sessions")).unwrap();
    std::fs::write(plain.join("sessions/rollout-shadow-resume.jsonl"), "{}").unwrap();
    let plain_shadows = dir.path().join("plain-shadows");
    let harness = CodexHarness::new()
        .with_executable(fixture_path())
        .with_account_home(&plain)
        .with_shadow_home_root(&plain_shadows);
    let mut req = request("scenario:resumed");
    req.resume = Some("shadow-resume".into());
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness, req, controls).await;
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::SessionStarted { session_id, .. } if session_id == "th-resumed"
    )), "{events:?}");
    assert!(!plain_shadows.exists());
}

#[tokio::test]
async fn signed_out_cli_emits_actionable_authentication_error() {
    const ISOLATED: &str = "MAST_TEST_SIGNED_OUT_CODEX_ISOLATED";
    if std::env::var_os(ISOLATED).is_none() {
        let profile = tempfile::Builder::new()
            .prefix("mast-first-run-")
            .tempdir()
            .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "signed_out_cli_emits_actionable_authentication_error"])
            .env(ISOLATED, "1")
            .env("HOME", profile.path())
            .env("MAST_DATA_DIR", profile.path().join("data"))
            .env("CLAUDE_CONFIG_DIR", profile.path().join("claude"))
            .env("CODEX_HOME", profile.path().join("codex"))
            .env("TMPDIR", std::env::temp_dir())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    for scenario in ["signed-out", "signed-out-login", "signed-out-required", "signed-out-notification", "signed-out-start"] {
        let (controls, _steer, _token) = controls("Yes");
        let events = run_to_end(&harness(), request(&format!("scenario:{scenario}")), controls).await;
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::Error { message, .. } | AgentEvent::Done { error: Some(message), .. }
                if message == "Authentication failed — sign in to Codex again."
        )), "{scenario}: {events:?}");
    }
    for (scenario, expected) in [("forbidden", "403 Forbidden: authentication required for this model"), ("server-failure", "500 Internal Server Error")] {
        let (controls, _steer, _token) = controls("Yes");
        let events = run_to_end(&harness(), request(&format!("scenario:{scenario}")), controls).await;
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::Done { error: Some(message), .. } if message == expected
        )), "{scenario}: {events:?}");
    }
}

#[tokio::test]
async fn reasoning_preserves_summary_parts_and_item_boundaries_per_thread() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:reasoning"), controls).await;
    let mut parent = String::new();
    let mut child = String::new();
    for event in &events {
        match event {
            AgentEvent::ReasoningDelta { text } => parent.push_str(text),
            AgentEvent::Subagent { event, .. } => {
                if let AgentEvent::ReasoningDelta { text } = event.as_ref() {
                    child.push_str(text);
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        parent,
        "**Implementing file badges**\n\n**Preparing fixture screenshots**\n\nChecking the final result."
    );
    assert_eq!(child, "**Checking layout**\n\nInspecting the output panel.");
}

#[tokio::test]
async fn codex_visualize_references_reach_the_transcript_text_intact() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:visualize"), controls).await;
    let text: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let refs = mast_proto::visualize::references(&text);
    assert_eq!(refs.len(), 2, "{text:?}");
    assert_eq!(refs[0].path, "/repo/work/chart.fragment.html");
    assert_eq!(refs[0].title, "Chart");
    assert!(!refs[0].wide);
    assert_eq!(refs[1].path, "/repo/work/map.html");
    assert!(refs[1].wide);
    // The streamed message is not re-emitted from its completed item.
    assert_eq!(text.matches("chart.fragment.html").count(), 1);
}

#[tokio::test]
async fn happy_path_maps_deltas_items_usage_and_done() {
    let (controls, _steer, _token) = controls("Yes");
    let mut req = request("scenario:happy");
    req.cwd = "/tmp".into();
    req.model_options.insert(
        "serviceTier".into(),
        serde_json::Value::String("fast".into()),
    );
    let events = run_to_end(&harness(), req, controls).await;

    // SessionStarted from thread/start's thread id.
    let starts: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::SessionStarted {
                harness,
                model,
                cwd,
                session_id,
                ..
            } => Some((harness, model, cwd, session_id)),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 1, "{events:?}");
    let (h, model, cwd, session_id) = starts[0];
    assert_eq!(*h, HarnessId::Codex);
    assert_eq!(model, "gpt-5.6-sol");
    assert_eq!(cwd, "/tmp");
    assert_eq!(session_id, "th-1");

    // Deltas — both wire spellings accepted.
    assert!(events.contains(&AgentEvent::TextDelta {
        text: "Hello".into()
    }));
    assert!(events.contains(&AgentEvent::ReasoningDelta {
        text: "thinking hard".into()
    }));
    assert!(events.contains(&AgentEvent::ReasoningDelta {
        text: "summary".into()
    }));

    // commandExecution: ToolCall at started only, exit code 1 => error result.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolCall { id, .. } if id == "c1"))
            .count(),
        1
    );
    assert!(events.contains(&AgentEvent::ToolCall {
        id: "c1".into(),
        call: ToolCall::Exec {
            command: "ls -la".into()
        },
    }));
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "c1".into(),
        is_error: true,
        output: Some("command output\n".into()),
        exit_code: Some(1),
        diff: None,
    }));

    // fileChange (single add): WriteFile, refreshed at completion.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                AgentEvent::ToolCall {
                    id,
                    call: ToolCall::WriteFile { path, content: None }
                } if id == "f1" && path == "/tmp/new.rs"
            ))
            .count(),
        2,
        "started + completion-refresh: {events:?}"
    );
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "f1".into(),
        is_error: false,
        output: None,
        exit_code: None,
        diff: None,
    }));

    // mcpToolCall with failed status.
    assert!(events.contains(&AgentEvent::ToolCall {
        id: "mcp1".into(),
        call: ToolCall::Mcp {
            server: "linear".into(),
            tool: "search".into(),
            input: Some(serde_json::json!({"q": "bug"})),
        },
    }));
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "mcp1".into(),
        is_error: true,
        output: Some(r#"{"message":"MCP request failed"}"#.into()),
        exit_code: None,
        diff: None,
    }));

    // webSearch lifecycle.
    assert!(events.contains(&AgentEvent::ToolCall {
        id: "w1".into(),
        call: ToolCall::WebSearch {
            query: "rust".into()
        },
    }));
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "w1".into(),
        is_error: false,
        output: None,
        exit_code: None,
        diff: None,
    }));

    // Completion-only todoList still opens and closes the lifecycle.
    assert!(events.contains(&AgentEvent::ToolCall {
        id: "td1".into(),
        call: ToolCall::Todo {
            items: vec![
                TodoItem {
                    text: "a".into(),
                    done: true
                },
                TodoItem {
                    text: "b".into(),
                    done: false
                },
            ]
        },
    }));
    assert!(events.contains(&AgentEvent::ToolResult {
        id: "td1".into(),
        is_error: false,
        output: None,
        exit_code: None,
        diff: None,
    }));

    // Streamed agentMessage must not re-emit its completed text…
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { text } if text == "Hello world")),
        "streamed message text re-emitted: {events:?}"
    );
    // …but a never-streamed one falls back to the completed text.
    assert!(events.contains(&AgentEvent::TextDelta {
        text: "unstreamed tail".into()
    }));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::AssistantMessageCompleted { .. }))
            .count(),
        2
    );

    // Usage rides just before the terminal Done.
    let usage_pos = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::Usage {
                    input_tokens: 42,
                    output_tokens: 7
                }
            )
        })
        .expect("usage emitted");
    let done_pos = events
        .iter()
        .position(|e| matches!(e, AgentEvent::Done { .. }))
        .expect("done emitted");
    assert!(usage_pos < done_pos);
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn steering_uses_turn_steer_with_expected_turn_id() {
    let (controls, steer, _token) = controls("Yes");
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
        .expect("Steered emitted: {events:?}");
    assert!(steered.0.is_some() && steered.1.is_some());
    assert_ne!(steered.0, steered.1);

    // The fake only emits this delta after verifying expectedTurnId + text.
    assert!(events.contains(&AgentEvent::TextDelta {
        text: "steered".into()
    }));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn rejected_steer_falls_back_to_a_follow_up_turn() {
    let (controls, steer, _token) = controls("Yes");
    steer
        .send(SteerMessage {
            prompt: "redirect please".into(),
            message_id: None,
        })
        .await
        .expect("steer queued");
    let events = run_to_end(&harness(), request("scenario:steer-race"), controls).await;

    // Two turns: the raced one completes, then the fallback carries the steer.
    let dones: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done { status, .. } => Some(*status),
            _ => None,
        })
        .collect();
    assert_eq!(
        dones,
        vec![DoneStatus::Completed, DoneStatus::Completed],
        "{events:?}"
    );
    let steered_pos = events
        .iter()
        .position(|e| matches!(e, AgentEvent::Steered { .. }))
        .expect("Steered emitted on fallback");
    let first_done_pos = events
        .iter()
        .position(|e| matches!(e, AgentEvent::Done { .. }))
        .expect("first done");
    assert!(
        first_done_pos < steered_pos,
        "fallback turn starts after the raced turn ends: {events:?}"
    );
    // Only emitted by the fake when the fallback turn/start carried the text.
    assert!(events.contains(&AgentEvent::TextDelta {
        text: "fallback".into()
    }));
}

#[tokio::test]
async fn approvals_round_trip_as_input_requests() {
    // Approvals must reach the ENGINE's input bridge (`request_input`) — and
    // the harness must NOT emit its own `InputRequested`/`InputResolved`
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
                    labels: vec!["Yes".into()],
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
    let mut req = request("scenario:approve");
    req.auto_approve = false;
    let events = run_to_end(&harness(), req, controls).await;

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "{events:?}");
    assert_eq!(asked[0].header, "Approve command");
    assert!(asked[0].question.contains("rm -rf /tmp/x"));
    assert_eq!(asked[0].options, vec!["Yes".to_string(), "No".to_string()]);
    assert_eq!(asked[1].header, "Approve file change");
    assert!(asked[1].question.contains("/tmp/a.rs"));
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::InputRequested { .. } | AgentEvent::InputResolved { .. }
        )),
        "harness must not emit input lifecycle events itself: {events:?}"
    );

    // The fake only completes the turn after seeing BOTH accept decisions.
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn mast_elicitation_is_accepted_and_other_servers_require_input() {
    let asked: Arc<Mutex<Vec<UserInputQuestion>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let (steer, steering) = mpsc::channel(8);
    let _steer = steer;
    let controls = RunControls {
        request_input: Box::new(move |questions| {
            seen.lock().unwrap().extend(questions.iter().cloned());
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(
                questions
                    .iter()
                    .map(|q| UserInputAnswer {
                        question_id: q.id.clone(),
                        labels: vec!["No".into()],
                    })
                    .collect(),
            );
            rx
        }),
        steering,
        interrupt: CancellationToken::new(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    let events = run_to_end(&harness(), gated_request("scenario:elicitation"), controls).await;
    let questions = asked.lock().unwrap();
    assert_eq!(questions.len(), 1);
    assert!(questions[0].question.contains("computer-use: Use Chrome?"));
    assert_eq!(questions[0].options, vec!["Yes", "No"]);
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn approval_no_answer_becomes_decline() {
    let (controls, _steer, _token) = controls("No");
    let mut req = request("scenario:decline");
    req.auto_approve = false;
    let events = run_to_end(&harness(), req, controls).await;

    // The fake only completes the turn after seeing the decline decision.
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
}

/// Non-yolo request: the run's own sandbox + "on-request" approvals.
fn gated_request(prompt: &str) -> RunRequest {
    let mut req = request(prompt);
    req.auto_approve = false;
    req
}

/// Controls whose input bridge records each question and then NEVER answers
/// (the sender is parked, not dropped): a user who walked away.
fn silent_controls() -> (
    RunControls,
    mpsc::Sender<SteerMessage>,
    CancellationToken,
    mpsc::UnboundedReceiver<UserInputQuestion>,
) {
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let token = CancellationToken::new();
    let (asked_tx, asked_rx) = mpsc::unbounded_channel();
    let parked: Arc<Mutex<Vec<oneshot::Sender<Vec<UserInputAnswer>>>>> =
        Arc::new(Mutex::new(Vec::new()));
    let controls = RunControls {
        request_input: Box::new(move |questions| {
            let (tx, rx) = oneshot::channel();
            parked.lock().unwrap().push(tx);
            for q in questions {
                let _ = asked_tx.send(q);
            }
            rx
        }),
        steering: steer_rx,
        interrupt: token.clone(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    (controls, steer_tx, token, asked_rx)
}

#[tokio::test]
async fn auto_approve_keeps_yolo_wire_and_never_asks_the_user() {
    // The fake verifies "never" + danger-full-access on thread/start AND
    // turn/start, accepts the stray approval without an answer from the user
    // (the bridge below answers "No" — it must not be consulted), and expects
    // the permission-profile request to be rejected as unsupported.
    let asked = Arc::new(Mutex::new(0usize));
    let seen = asked.clone();
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let _steer = steer_tx;
    let controls = RunControls {
        request_input: Box::new(move |_| {
            *seen.lock().unwrap() += 1;
            let (_tx, rx) = oneshot::channel();
            rx
        }),
        steering: steer_rx,
        interrupt: CancellationToken::new(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    let mut req = request("scenario:ask-yolo");
    // A requested workspace-write sandbox is widened under auto_approve
    // (read-only is the exception: it stays read-only, auto-approve off).
    req.sandbox = SandboxLevel::WorkspaceWrite;
    let events = run_to_end(&harness(), req, controls).await;
    assert_eq!(*asked.lock().unwrap(), 0, "{events:?}");
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn non_yolo_run_honors_the_requested_sandbox() {
    let (controls, _steer, _token) = controls("Yes");
    let mut req = gated_request("scenario:ask-readonly");
    req.sandbox = SandboxLevel::ReadOnly;
    let events = run_to_end(&harness(), req, controls).await;
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn file_change_approval_lists_paths_from_the_item_and_carries_reason() {
    // codex-cli 0.154.0's fileChange approval has only an itemId; the paths
    // come from the item's `item/started`. The scenario:approve fake emits
    // exactly that shape (plus a command request with a `reason`).
    let asked: Arc<Mutex<Vec<UserInputQuestion>>> = Arc::new(Mutex::new(Vec::new()));
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let _steer = steer_tx;
    let seen = asked.clone();
    let controls = RunControls {
        request_input: Box::new(move |questions| {
            seen.lock().unwrap().extend(questions.iter().cloned());
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(
                questions
                    .iter()
                    .map(|q| UserInputAnswer {
                        question_id: q.id.clone(),
                        labels: vec!["Yes".into()],
                    })
                    .collect(),
            );
            rx
        }),
        steering: steer_rx,
        interrupt: CancellationToken::new(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    let events = run_to_end(&harness(), gated_request("scenario:approve"), controls).await;
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2, "{events:?}");
    assert!(asked[0].question.contains("Reason: outside the workspace"));
    assert_eq!(asked[1].header, "Approve file change");
    assert!(asked[1].question.contains("/tmp/a.rs"), "{:?}", asked[1]);
}

#[tokio::test]
async fn subagent_thread_approval_is_labelled_and_declined_on_no() {
    let (controls, _steer, _token) = controls("No");
    let events = run_to_end(&harness(), gated_request("scenario:ask-subagent"), controls).await;
    // The fake completes only after seeing `decline` for the child's request.
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
    let asked: Arc<Mutex<Vec<UserInputQuestion>>> = Arc::new(Mutex::new(Vec::new()));
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let _steer = steer_tx;
    let seen = asked.clone();
    let controls = RunControls {
        request_input: Box::new(move |questions| {
            seen.lock().unwrap().extend(questions.iter().cloned());
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Vec::new());
            rx
        }),
        steering: steer_rx,
        interrupt: CancellationToken::new(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    run_to_end(&harness(), gated_request("scenario:ask-subagent"), controls).await;
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].header, "Approve command (subagent)");
    assert!(asked[0].question.contains("make deploy"));
}

#[tokio::test]
async fn permission_profile_request_grants_on_yes_and_nothing_on_no() {
    for (label, expect) in [("Yes", "granted"), ("No", "refused")] {
        let (controls, _steer, _token) = controls(label);
        let events = run_to_end(
            &harness(),
            gated_request("scenario:ask-permissions"),
            controls,
        )
        .await;
        assert!(
            events.contains(&AgentEvent::TextDelta {
                text: expect.into()
            }),
            "{label}: {events:?}"
        );
    }
}

#[tokio::test]
async fn dropped_input_channel_cancels_instead_of_allowing() {
    let (steer_tx, steer_rx) = mpsc::channel(8);
    let _steer = steer_tx;
    let controls = RunControls {
        // The resolver is dropped immediately — the engine tore the run down.
        request_input: Box::new(|_| oneshot::channel().1),
        steering: steer_rx,
        interrupt: CancellationToken::new(),
        context_profile: None,
        approval: None,
        user_config: Default::default(),
    };
    let events = run_to_end(&harness(), gated_request("scenario:ask-dropped"), controls).await;
    // The fake only aborts the turn after seeing `cancel` (anything else
    // fails it), so an Interrupted-mapped Done proves the deny-and-abort.
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Interrupted,
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn app_server_exit_with_pending_approval_ends_errored_not_hung() {
    let (controls, _steer, _token, mut asked) = silent_controls();
    let events = run_to_end(&harness(), gated_request("scenario:ask-eof"), controls).await;
    assert!(asked.try_recv().is_ok(), "approval reached the user");
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Errored,
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn steering_lands_while_an_approval_is_pending() {
    let (controls, steer, _token, mut asked) = silent_controls();
    let stream = harness()
        .run(gated_request("scenario:ask-steer"), controls)
        .await
        .expect("run starts");
    // Steer only once the approval is actually waiting on the user.
    let events = tokio::time::timeout(Duration::from_secs(10), async move {
        let question = asked.recv().await.expect("approval surfaced");
        assert_eq!(question.header, "Approve command");
        steer
            .send(SteerMessage {
                prompt: "redirect please".into(),
                message_id: None,
            })
            .await
            .expect("steer queued");
        stream
            .map(|r| r.expect("stream event"))
            .collect::<Vec<_>>()
            .await
    })
    .await
    .expect("steer completed in time");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Steered { .. })),
        "{events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn interrupt_lands_while_an_approval_is_pending() {
    let (controls, _steer, token, mut asked) = silent_controls();
    let stream = harness()
        .run(gated_request("scenario:ask-interrupt"), controls)
        .await
        .expect("run starts");
    let events = tokio::time::timeout(Duration::from_secs(10), async move {
        asked.recv().await.expect("approval surfaced");
        token.cancel();
        stream
            .map(|r| r.expect("stream event"))
            .collect::<Vec<_>>()
            .await
    })
    .await
    .expect("interrupt completed in time");
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Interrupted,
            result: None,
            error: None,
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn interrupt_sends_turn_interrupt_and_maps_aborted() {
    let (controls, _steer, token) = controls("Yes");
    let mut stream = harness()
        .run(request("scenario:interrupt"), controls)
        .await
        .expect("run starts");

    let events = tokio::time::timeout(Duration::from_secs(10), async move {
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("stream event");
            if matches!(&ev, AgentEvent::TextDelta { text } if text == "working") {
                token.cancel(); // interrupt mid-turn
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
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn unresponsive_child_is_reaped_with_interrupted_done() {
    let harness = CodexHarness::new()
        .with_executable(fixture_path())
        .with_graces(Duration::from_millis(100), Duration::from_millis(500));
    let (controls, _steer, token) = controls("Yes");
    let mut stream = harness
        .run(request("scenario:wedge"), controls)
        .await
        .expect("run starts");

    let events = tokio::time::timeout(Duration::from_secs(10), async move {
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("stream event");
            if matches!(&ev, AgentEvent::TextDelta { text } if text == "working") {
                token.cancel();
            }
            events.push(ev);
        }
        events
    })
    .await
    .expect("escalation completed in time");

    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Interrupted,
            result: None,
            error: None,
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn turn_failed_maps_to_errored_done() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:fail"), controls).await;
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Errored,
            result: None,
            error: Some("boom".into()),
            session_id: Some("th-1".into()),
        })
    );
}

#[tokio::test]
async fn resume_falls_back_to_fresh_thread() {
    let (controls, _steer, _token) = controls("Yes");
    let mut req = request("scenario:resumed");
    req.resume = Some("resume-fail".into());
    let events = run_to_end(&harness(), req, controls).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::SessionStarted { session_id, .. } if session_id == "th-fresh"
        )),
        "fresh thread expected: {events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::Done {
            status: DoneStatus::Completed,
            result: None,
            error: None,
            session_id: Some("th-fresh".into()),
        })
    );
}

#[tokio::test]
async fn resume_reuses_the_existing_thread() {
    let (controls, _steer, _token) = controls("Yes");
    let mut req = request("scenario:resumed");
    req.resume = Some("resume-ok".into());
    let events = run_to_end(&harness(), req, controls).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::SessionStarted { session_id, .. } if session_id == "th-resumed"
        )),
        "resumed thread expected: {events:?}"
    );
}

#[tokio::test]
async fn missing_binary_is_not_installed() {
    let harness = CodexHarness::new().with_executable("/nonexistent/codex-nowhere");
    let (controls, _steer, _token) = controls("Yes");
    let err = harness
        .run(request("scenario:happy"), controls)
        .await
        .err()
        .expect("spawn fails");
    assert!(matches!(err, HarnessError::NotInstalled(_)), "{err:?}");
}

#[tokio::test]
async fn models_discovers_visible_catalog_with_pagination() {
    let models = harness().models().await.expect("models");
    assert_eq!(models.len(), 3);
    assert_eq!(models[0].id, "gpt-6-astra");
    assert_eq!(models[1].id, "gpt-5.6-terra");
    assert_eq!(models[2].id, "gpt-5.6-sol");
    assert!(models[0].reasoning_levels.contains(&ReasoningLevel::Ultra));
    assert!(models.iter().any(|m| m.id == "gpt-5.6-sol"));
    let tier = models[0]
        .options
        .iter()
        .find(|option| option.id == "serviceTier")
        .expect("Astra service tier");
    assert_eq!(tier.choices[0].id, "default");
    assert_eq!(tier.choices[1].id, "fast");
    assert_eq!(tier.choices.len(), 2, "priority and fast dedupe");

    // A failed probe stays useful and includes the new model in the fallback.
    let failure_executable = ["/usr/bin/false", "/bin/false"]
        .into_iter()
        .find(|path| std::path::Path::new(path).is_file())
        .expect("system false executable");
    let fallback = CodexHarness::new()
        .with_executable(failure_executable)
        .models()
        .await
        .expect("fallback models");
    assert_eq!(fallback.len(), 9);
    assert_eq!(fallback[0].id, "gpt-6-astra");

    let missing = CodexHarness::new().with_executable("/nonexistent/codex-nowhere");
    // models() requires a resolvable binary… but with_executable trusts the
    // caller's path, so only the default resolution can report NotInstalled —
    // exercise the harness identity surface instead.
    assert_eq!(missing.id(), HarnessId::Codex);
    // "Codex" — comet composer/defaults.ts HARNESS_LABEL (and the registry's
    // lazy descriptor must stay in lockstep).
    assert_eq!(missing.display_name(), "Codex");
    assert_eq!(missing.reasoning_levels().len(), 7);
}

#[tokio::test]
async fn model_discovery_process_uses_configured_private_cwd() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let discovery = dir.path().join("profile-model-discovery");
    let observed = dir.path().join("observed-cwd");
    let wrapper = dir.path().join("codex-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\npwd > \"{}\"\nexec \"{}\" \"$@\"\n",
            observed.display(),
            fixture_path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    CodexHarness::new()
        .with_executable(wrapper)
        .with_model_discovery_cwd(&discovery)
        .models()
        .await
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(observed).unwrap().trim(),
        discovery.canonicalize().unwrap().to_string_lossy()
    );
}

#[tokio::test]
async fn resumed_parent_recovers_v1_and_v2_child_owners_without_replaying_chips() {
    for mode in ["v1", "v2"] {
        let mut req = request("scenario:resumed-child");
        req.resume = Some(format!("resume-with-child-{mode}"));
        let (controls, _steer, _token) = controls("Yes");
        let events = run_to_end(&harness(), req, controls).await;
        assert!(
            !events.iter().any(
                |e| matches!(e, AgentEvent::ToolCall { call, .. } if call.is_subagent_spawn())
            )
        );
        assert!(events.iter().any(|e| matches!(e,
            AgentEvent::Subagent { parent_tool_use_id, event }
            if parent_tool_use_id == "spawn-alpha" && matches!(event.as_ref(), AgentEvent::TextDelta { text } if text == "resumed alpha")
        )), "{mode}: {events:?}");
    }
}

#[tokio::test]
async fn v2_lifecycle_reuses_chips_and_reopens_the_same_child_for_followup() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:v2-lifecycle"), controls).await;
    let spawns: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCall { id, call } if call.is_subagent_spawn() => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(spawns, ["spawn-alpha", "spawn-beta"]);
    let mut alpha_text = String::new();
    let mut alpha_users = Vec::new();
    let mut alpha_done = Vec::new();
    for e in &events {
        if let AgentEvent::Subagent {
            parent_tool_use_id,
            event,
        } = e
        {
            assert!(spawns.contains(&parent_tool_use_id.as_str()));
            if parent_tool_use_id == "spawn-alpha" {
                match event.as_ref() {
                    AgentEvent::TextDelta { text } => alpha_text.push_str(text),
                    AgentEvent::UserMessage { text } => alpha_users.push(text.as_str()),
                    AgentEvent::Done { status, error, .. } => {
                        alpha_done.push((*status, error.as_deref()))
                    }
                    _ => {}
                }
            }
        }
    }
    assert_eq!(alpha_text, "first alpha\n\nsecond alpha\n\n");
    assert_eq!(alpha_users, ["First assignment"]);
    assert_eq!(
        alpha_done,
        [
            (DoneStatus::Completed, None),
            (DoneStatus::Errored, Some("followup failed"))
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Done { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn v1_spawns_bind_children_and_controls_do_not_create_agents() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:v1-subagents"), controls).await;
    let spawns: std::collections::HashSet<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCall { id, call } if call.is_subagent_spawn() => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        spawns,
        std::collections::HashSet::from(["spawn-alpha", "spawn-beta"])
    );
    for e in &events {
        if let AgentEvent::Subagent {
            parent_tool_use_id, ..
        } = e
        {
            assert!(spawns.contains(parent_tool_use_id.as_str()), "{e:?}");
        }
    }
    for (owner, text) in [
        ("spawn-alpha", "alpha answer"),
        ("spawn-beta", "beta answer"),
    ] {
        assert!(events.iter().any(|e| matches!(e,
            AgentEvent::Subagent { parent_tool_use_id, event }
            if parent_tool_use_id == owner && matches!(event.as_ref(), AgentEvent::TextDelta { text: t } if t == text)
        )));
    }
    assert!(events.iter().any(|e| matches!(e,
        AgentEvent::Subagent { parent_tool_use_id, event }
        if parent_tool_use_id == "spawn-beta" && matches!(event.as_ref(), AgentEvent::ToolCall { id, .. } if id == "beta-tool")
    )));
    assert!(events.iter().any(|e| matches!(e,
        AgentEvent::Subagent { parent_tool_use_id, event }
        if parent_tool_use_id == "spawn-beta" && matches!(event.as_ref(), AgentEvent::UserMessage { text } if text == "Also check gamma")
    )));
    assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::Subagent { event, .. } if matches!(event.as_ref(), AgentEvent::Done { .. }))).count(), 2);
    let parent: String = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(parent, "parent answer");
}

#[tokio::test]
async fn child_identity_survives_early_output_and_later_activity_ids() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:child-identity"), controls).await;
    let spawn = events
        .iter()
        .position(|e| {
            matches!(e,
                AgentEvent::ToolCall { id, .. } if id == "spawn-alpha"
            )
        })
        .unwrap();
    let early = events.iter().position(|e| matches!(e,
        AgentEvent::Subagent { parent_tool_use_id, event }
        if parent_tool_use_id == "spawn-alpha"
            && matches!(event.as_ref(), AgentEvent::TextDelta { text } if text == "early alpha")
    )).unwrap();
    assert!(
        spawn < early,
        "the chip must exist before buffered traffic binds"
    );
    let mut alpha = String::new();
    let mut beta = String::new();
    for e in &events {
        if let AgentEvent::Subagent {
            parent_tool_use_id,
            event,
        } = e
        {
            assert!(matches!(
                parent_tool_use_id.as_str(),
                "spawn-alpha" | "spawn-beta"
            ));
            if let AgentEvent::TextDelta { text } = event.as_ref() {
                if parent_tool_use_id == "spawn-alpha" {
                    alpha.push_str(text);
                } else {
                    beta.push_str(text);
                }
            }
        }
    }
    assert_eq!(alpha, "early alphalater alpha");
    assert_eq!(beta, "beta outputbeta continues");
    let parent: String = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(parent, "parent output");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Done { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn child_thread_routing_tags_and_never_settles_parent() {
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness(), request("scenario:subagent"), controls).await;

    // Exactly one Done — the child's turn/completed must NOT settle the
    // parent turn (the swallowed-catch-all bug class this table exists for).
    let dones: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, AgentEvent::Done { .. }).then_some(i))
        .collect();
    assert_eq!(dones.len(), 1, "one parent Done only: {events:?}");

    // Parent output that follows the child's turn/completed still streams.
    let late_parent = events
        .iter()
        .position(|e| matches!(e, AgentEvent::TextDelta { text } if text == "parent still going"))
        .expect("parent delta after child turn end");
    assert!(late_parent < dones[0]);

    // The spawn chip lives on the parent feed, named from the agent path,
    // and resolves when the activity completes.
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolCall { id, call: ToolCall::Unknown { name, .. } }
            if id == "call_alpha" && name == "Agent: alpha"
    )));
    assert!(events.iter().any(
        |e| matches!(e, AgentEvent::ToolResult { id, is_error: false, .. } if id == "call_alpha")
    ));
    // The root's own subAgentActivity produces no chip.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolCall { id, .. } if id == "call_root")),
        "root self-activity must not register or render: {events:?}"
    );

    // Child deltas and items arrive tagged with the spawn call id — never
    // bare (child threads stream deltas on this wire; live-verified 0.146.1).
    assert!(events.contains(&AgentEvent::Subagent {
        parent_tool_use_id: "call_alpha".into(),
        event: Box::new(AgentEvent::TextDelta {
            text: "child says hi".into()
        }),
    }));
    assert!(events.contains(&AgentEvent::Subagent {
        parent_tool_use_id: "call_alpha".into(),
        event: Box::new(AgentEvent::ToolCall {
            id: "cs1".into(),
            call: ToolCall::Exec {
                command: "echo hi".into()
            },
        }),
    }));
    assert!(events.contains(&AgentEvent::Subagent {
        parent_tool_use_id: "call_alpha".into(),
        event: Box::new(AgentEvent::ToolResult {
            id: "cs1".into(),
            is_error: false,
            output: None,
            exit_code: Some(0),
            diff: None,
        }),
    }));
    // The parent's steer (a userMessage item on the CHILD thread) arrives as
    // exactly one tagged UserMessage — completed only, never doubled by the
    // started lifecycle event, never leaked untagged.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                AgentEvent::Subagent { parent_tool_use_id, event }
                    if parent_tool_use_id == "call_alpha"
                        && matches!(event.as_ref(), AgentEvent::UserMessage { text } if text == "also check the rebuild")
            ))
            .count(),
        1,
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::UserMessage { .. })),
        "steer leaked into the parent feed: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolCall { id, .. } if id == "cs1")),
        "child tool call leaked into the parent feed: {events:?}"
    );

    // The child's turn/completed (and later thread/closed) become tagged
    // terminal events — real fan-outs never call close_agent, so the turn
    // end is what flips the chip off "running".
    assert!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                AgentEvent::Subagent { parent_tool_use_id, event }
                    if parent_tool_use_id == "call_alpha"
                        && matches!(event.as_ref(), AgentEvent::Done { status: DoneStatus::Completed, .. })
            ))
            .count()
            >= 1,
        "{events:?}"
    );
    // The tagged terminal must arrive from turn/completed — BEFORE the
    // parent delta that follows it in the script (not only at thread/closed).
    let child_done = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::Subagent { parent_tool_use_id, event }
                    if parent_tool_use_id == "call_alpha"
                        && matches!(event.as_ref(), AgentEvent::Done { .. })
            )
        })
        .expect("tagged done");
    let late_parent_delta = events
        .iter()
        .position(|e| matches!(e, AgentEvent::TextDelta { text } if text == "parent still going"))
        .expect("parent delta");
    assert!(child_done < late_parent_delta, "{events:?}");
}

/// Run once per multi-agent mode using a wrapper supplied via
/// CODEX_SUBAGENT_TEST_EXECUTABLE. The wrapper can set feature flags for its
/// process without changing the user's config. This deliberately consumes
/// model calls and is never part of the offline suite.
#[tokio::test]
#[ignore = "real Codex spawn, followup and resume; needs install, auth and network"]
async fn live_subagent_spawn_and_followup_keep_one_transcript() {
    let executable = std::env::var_os("CODEX_SUBAGENT_TEST_EXECUTABLE")
        .expect("set CODEX_SUBAGENT_TEST_EXECUTABLE to a wrapper selecting v1 or v2");
    let harness = CodexHarness::new().with_executable(executable);
    let cwd = tempfile::tempdir().unwrap();
    let mut req = request(
        "This is an integration smoke test. Spawn EXACTLY ONE subagent (name it alpha if naming is supported). Its entire task is: reply exactly child-first. It must not use any tools or spawn agents. Wait for it to finish, then reply exactly parent-first. Do not close the child; we will reuse it. Do not inspect or change any files.",
    );
    req.cwd = cwd.path().display().to_string();
    req.reasoning = Some(ReasoningLevel::Low);
    if let Ok(model) = std::env::var("CODEX_SUBAGENT_TEST_MODEL") {
        req.model = Some(model);
    }
    let (run_controls, mut steer, mut interrupt) = controls("Yes");
    let mut stream = harness
        .run(req.clone(), run_controls)
        .await
        .expect("run starts");
    let mut events = Vec::new();
    for turn in 0..3 {
        if turn == 1 {
            steer.send(SteerMessage {
                prompt: "Reuse the SAME existing subagent for one more task: reply exactly child-second. Use followup_task if available, otherwise send_input. Do not spawn a new agent. Wait for it to finish, then reply exactly parent-second. Do not inspect or change files.".into(),
                message_id: None,
            }).await.unwrap();
        }
        if turn == 2 {
            // End the first app-server process while idle, then resume the
            // parent in a fresh process and address its already-known child.
            interrupt.cancel();
            tokio::time::timeout(Duration::from_secs(10), async {
                while stream.next().await.is_some() {}
            })
            .await
            .expect("old app-server stops");
            req.resume = events.iter().find_map(|e| match e {
                AgentEvent::SessionStarted { session_id, .. } => Some(session_id.clone()),
                _ => None,
            });
            req.prompt = "The app-server has restarted. Reuse the SAME existing subagent again: reply exactly child-third. Use followup_task if available. Otherwise first use resume_agent with the existing child's id to reactivate it, then send_input. Do not spawn another agent. Wait for its actual child-third reply before replying exactly parent-third. If a tool fails, recover using the same child id; never claim the child finished without its reply. Do not inspect or change files.".into();
            let (run_controls, new_steer, new_interrupt) = controls("Yes");
            steer = new_steer;
            interrupt = new_interrupt;
            stream = harness
                .run(req.clone(), run_controls)
                .await
                .expect("parent resumes");
        }
        let result = tokio::time::timeout(Duration::from_secs(120), async {
            while let Some(event) = stream.next().await {
                let event = event.expect("stream event");
                let done = matches!(event, AgentEvent::Done { .. });
                let failed = matches!(
                    event,
                    AgentEvent::Done {
                        status: DoneStatus::Errored | DoneStatus::Interrupted,
                        ..
                    }
                );
                events.push(event);
                assert!(!failed, "parent failed: {:?}", events.last());
                if done {
                    return;
                }
            }
            panic!("stream ended before parent completion");
        })
        .await;
        if result.is_err() {
            interrupt.cancel();
        }
        result.expect("live turn finishes within 120 seconds");
    }
    drop(stream);
    if let Some(path) = std::env::var_os("CODEX_SUBAGENT_TEST_CAPTURE") {
        std::fs::write(path, serde_json::to_vec_pretty(&events).unwrap()).unwrap();
    }
    let spawns: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCall { id, call } if call.is_subagent_spawn() => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(spawns.len(), 1, "one original spawn: {spawns:?}");
    if let Ok(mode) = std::env::var("CODEX_SUBAGENT_TEST_MODE") {
        let expected = match mode.as_str() {
            "v1" => "collabAgentToolCall",
            "v2" => "subAgentActivity",
            _ => panic!("unknown mode {mode}"),
        };
        assert!(
            events.iter().any(|e| matches!(e,
                AgentEvent::ToolCall { call: ToolCall::Unknown { input: Some(input), .. }, .. }
                if input.get("type").and_then(serde_json::Value::as_str) == Some(expected)
            )),
            "the model must actually use {mode}"
        );
    }
    let mut text = String::new();
    let mut terminals = 0;
    for event in &events {
        if let AgentEvent::Subagent {
            parent_tool_use_id,
            event,
        } = event
        {
            assert_eq!(parent_tool_use_id, spawns[0]);
            if let AgentEvent::TextDelta { text: delta } = event.as_ref() {
                text.push_str(delta);
            }
            if matches!(
                event.as_ref(),
                AgentEvent::Done {
                    status: DoneStatus::Completed,
                    ..
                }
            ) {
                terminals += 1;
            }
        }
    }
    for reply in ["child-first", "child-second", "child-third"] {
        assert_eq!(text.matches(reply).count(), 1, "child transcript: {text:?}");
    }
    assert_eq!(terminals, 3, "one child completion per assignment");
}

/// Live smoke against the REAL codex app-server (installed + authed):
/// one trivial turn, ending on turn/completed.
/// `cargo test -p mast-harness --test codex -- --ignored`.
#[tokio::test]
#[ignore = "spawns the real codex app-server; needs install + auth + network"]
async fn live_real_app_server_single_turn() {
    let harness = CodexHarness::new();
    let mut req = request("Reply with exactly the word: pong");
    req.cwd = std::env::temp_dir().display().to_string();
    let (controls, _steer, _token) = controls("Yes");
    let mut stream = harness.run(req, controls).await.expect("run starts");
    // The session parks after the turn (steering mailbox open) — collect up
    // to the first Done, not stream end.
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
async fn commands_come_from_skills_list() {
    let h = harness();
    let commands = h.commands("").await.expect("discovery succeeds");
    assert_eq!(
        commands.len(),
        2,
        "same-name skills across cwd groups dedupe: {commands:?}"
    );
    assert_eq!(commands[0].name, "imagegen");
    assert_eq!(
        commands[0].description, "Generate or edit images",
        "interface.shortDescription wins over the model-facing paragraph"
    );
    assert_eq!(commands[1].name, "bare");
    assert_eq!(
        commands[1].description, "No interface block",
        "top-level description is the fallback"
    );
    assert_eq!(h.commands("").await.expect("second probe"), commands);
}

#[tokio::test]
async fn commands_refresh_newly_installed_skills_without_restarting() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let counter = temp.path().join("probe-count");
    let server = temp.path().join("fake-codex-refresh.sh");
    let script = format!(
        r#"#!/bin/sh
counter="{}"
n=0
[ -f "$counter" ] && n=$(cat "$counter")
n=$((n + 1))
printf '%s' "$n" > "$counter"
rid() {{ printf '%s' "$1" | sed 's/.*"id":\([0-9]*\).*/\1/'; }}
read -r line || exit 1
printf '{{"id":%s,"result":{{}}}}\n' "$(rid "$line")"
read -r line || exit 1
read -r line || exit 1
printf '{{"id":%s,"result":{{"data":[{{"cwd":"","skills":[{{"name":"skill-%s","description":"fresh"}}]}}]}}}}\n' "$(rid "$line")" "$n"
exec sleep 30
"#,
        counter.display()
    );
    std::fs::write(&server, script).unwrap();
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();

    let h = CodexHarness::new().with_executable(&server);
    let first = h.commands("").await.expect("first discovery");
    let second = h.commands("").await.expect("refreshed discovery");

    assert_eq!(first[0].name, "skill-1");
    assert_eq!(second[0].name, "skill-2");
}

/// Live smoke against the real CLI: `cargo test -p mast-harness --test
/// codex -- --ignored live_commands`.
#[tokio::test]
#[ignore]
async fn live_commands_discovery() {
    let h = CodexHarness::new();
    let commands = h.commands("").await.expect("live discovery");
    eprintln!("{} commands, first: {:?}", commands.len(), commands.first());
}

#[tokio::test]
async fn title_run_preserves_read_only_and_replaces_coding_instructions() {
    let (controls, _steer, token) = controls("Yes");
    let stream = harness()
        .run_title(request("scenario:title"), controls)
        .await
        .unwrap();
    let events = tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = stream;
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

#[tokio::test]
async fn image_generation_fake_lifecycle_reaches_done_without_inline_payload() {
    for scenario in ["success", "failure", "missing-path"] {
        let (controls, _steer, _token) = controls("Yes");
        let events = run_to_end(
            &harness(),
            request(&format!("scenario:image-{scenario}")),
            controls,
        )
        .await;
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
        let results: Vec<_> = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    AgentEvent::ToolCall { .. }
                        | AgentEvent::ToolResult { .. }
                        | AgentEvent::GeneratedImage { .. }
                        | AgentEvent::Error { .. }
                )
            })
            .collect();
        assert_eq!(results.len(), 4);
        assert!(matches!(results[0], AgentEvent::ToolCall { .. }));
        assert!(matches!(results[1], AgentEvent::ToolCall { .. }));
        assert!(
            matches!(results[2], AgentEvent::ToolResult { is_error, .. } if *is_error == (scenario != "success"))
        );
        assert_eq!(
            matches!(results[3], AgentEvent::GeneratedImage { .. }),
            scenario == "success"
        );
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("INLINE_IMAGE_SENTINEL")
        );
    }
}

/// Opt-in provider smoke; the engine integration test verifies the subsequent
/// import lands under profile uploads. See docs/internal/generated-images-validation.md.
#[tokio::test]
#[ignore = "consumes image quota; requires real Codex auth and image generation access"]
async fn real_image_generation_smoke() {
    let (controls, _steer, token) = controls("Yes");
    let mut req = request(
        "Use image generation to create a small green goblin portrait. Generate an image, not text or code.",
    );
    req.model = None;
    req.reasoning = None;
    req.cwd = std::env::temp_dir().display().to_string();
    let mut stream = CodexHarness::new().run(req, controls).await.unwrap();
    let events = tokio::time::timeout(Duration::from_secs(300), async {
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
    .expect("generation completes in five minutes");
    token.cancel();
    let path = events
        .iter()
        .find_map(|e| {
            if let AgentEvent::GeneratedImage { path, .. } = e {
                Some(path)
            } else {
                None
            }
        })
        .expect("Codex returns savedPath");
    assert!(std::path::Path::new(path).is_absolute());
    assert!(std::path::Path::new(path).is_file());
    assert!(serde_json::to_vec(&events).unwrap().len() < 64 * 1024);
}

fn agent_tools_injection() -> mast_harness::AgentToolsInjection {
    mast_harness::AgentToolsInjection {
        claude_isolated_worker: false,
        tool_policy: None,
        autonomous_leaf: false,
        keep_user_mast_servers: true,
        server_name: "mast-agent".into(),
        command: PathBuf::from("/opt/mast/bin/mast"),
        args: vec!["mcp".into()],
        env: std::collections::BTreeMap::from([("MAST_AGENT_TOKEN".into(), "tok-1".into())]),
    }
}

fn text_of(events: &[AgentEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Codex gets the Mast MCP server through the thread's `config` override
/// layer only when the engine injects it; a plain run carries no
/// `mcp_servers` keys at all (the user's `config.toml` stays authoritative).
#[tokio::test]
async fn agent_tools_ride_thread_start_config_only_when_injected() {
    let harness = harness();
    assert!(harness.supports_agent_tools());

    let (controls_a, _steer_a, _token_a) = controls("Yes");
    let stream = harness
        .run_with_agent_tools(
            request("scenario:agent-tools"),
            controls_a,
            agent_tools_injection(),
        )
        .await
        .expect("run starts");
    let events = tokio::time::timeout(
        Duration::from_secs(10),
        stream.map(|r| r.expect("stream event")).collect::<Vec<_>>(),
    )
    .await
    .expect("run finished in time");
    assert_eq!(text_of(&events), "tools:yes", "{events:?}");

    let (controls_b, _steer_b, _token_b) = controls("Yes");
    let events = run_to_end(&harness, request("scenario:agent-tools"), controls_b).await;
    assert_eq!(text_of(&events), "tools:no", "{events:?}");
}

/// A 200K window chosen by Mast reaches `thread/start`; without one the
/// thread carries no override and Codex keeps the model's own window.
#[tokio::test]
async fn selected_context_window_reaches_thread_start_only_when_chosen() {
    let harness = harness();
    let mut windowed = request("scenario:context-window");
    windowed
        .model_options
        .insert("contextWindow".into(), serde_json::json!("200000"));
    let (controls_a, _steer_a, _token_a) = controls("Yes");
    let events = run_to_end(&harness, windowed, controls_a).await;
    assert_eq!(text_of(&events), "window:200000", "{events:?}");

    let (controls_b, _steer_b, _token_b) = controls("Yes");
    let events = run_to_end(&harness, request("scenario:context-window"), controls_b).await;
    assert_eq!(text_of(&events), "window:none", "{events:?}");
}

/// A window above the model's cached limit never reaches `thread/start`; one
/// within it does.
#[tokio::test]
async fn a_window_above_the_models_limit_is_not_sent() {
    let account = tempfile::tempdir().unwrap();
    std::fs::write(
        account.path().join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5.6-sol","context_window":128000}]}"#,
    )
    .unwrap();
    let harness = harness().with_account_home(account.path());
    for (window, expected) in [("200000", "window:none"), ("64000", "window:other")] {
        let mut req = request("scenario:context-window");
        req.model_options.insert("contextWindow".into(), serde_json::json!(window));
        let (controls, _steer, _token) = controls("Yes");
        let events = run_to_end(&harness, req, controls).await;
        assert_eq!(text_of(&events), expected, "{window}: {events:?}");
    }
}

/// Each `thread/compacted` becomes one countable `compaction` diagnostic with
/// its own id, so the trial can count them per turn.
#[tokio::test]
async fn compactions_are_recorded_as_usage_diagnostics() {
    let harness = harness();
    let (controls, _steer, _token) = controls("Yes");
    let events = run_to_end(&harness, request("scenario:compaction"), controls).await;
    let ids: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::UsageDiagnostic { diagnostic } if diagnostic.category == "compaction" => {
                Some(diagnostic.id.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["compaction-t-1-1", "compaction-t-1-2"], "{events:?}");
}

#[path = "../../../test_support/isolation.rs"]
mod test_isolation;
