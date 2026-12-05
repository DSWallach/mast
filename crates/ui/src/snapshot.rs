//! Offscreen snapshots for test fixtures: Metal on macOS, Vulkan on Linux. No native window is created.
mod code_reference;
use std::{path::PathBuf, sync::Arc};

use gpui::{App, AppContext, Entity, HeadlessAppContext, Pixels, Render, Size, Window};

use crate::{
    theme::{Appearance, Theme},
    ui_style::{self, UiLayout},
};

/// Render a fixture into `$CARGO_TARGET_DIR/snapshots/<name>.png`.
///
/// The builder may install fixture-specific globals and construct the root view.
/// Names are single path components so snapshots cannot escape the output directory.
/// macOS needs a Metal device and access to macOS services. Linux needs a Vulkan driver
/// (`scripts/ui-preview.sh` pins lavapipe) and opens no window, compositor or display connection.
pub fn render_to_png<V: Render + 'static>(
    name: &str,
    size: Size<Pixels>,
    appearance: Appearance,
    build_view: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> anyhow::Result<PathBuf> {
    render_to_png_with_layout(name, size, UiLayout::default(), appearance, build_view)
}

/// Render a fixture with an independently selected layout.
pub fn render_to_png_with_layout<V: Render + 'static>(
    name: &str,
    size: Size<Pixels>,
    layout: UiLayout,
    appearance: Appearance,
    build_view: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "invalid snapshot name"
    );
    let native = gpui_platform::current_platform(true);
    let mut cx = HeadlessAppContext::with_platform(
        native.text_system(),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.update(|cx| {
        gpui_base::init(cx);
        ui_style::init_with_layout(layout, cx);
        Theme::install(appearance, cx);
    });
    let window = cx.open_window(size, build_view)?;
    cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear())?;
    // GPUI animation elements use wall-clock time; settle entrance animations.
    std::thread::sleep(std::time::Duration::from_millis(800));
    cx.run_until_parked();
    cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear())?;
    let image = cx.capture_screenshot(window.into())?;
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let directory = target.join("snapshots");
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{name}.png"));
    image.save(&path)?;
    Ok(path)
}

pub fn code_reference_fixture(window: &mut Window, cx: &mut App) -> Entity<impl Render + use<>> {
    code_reference::fixture(window, cx)
}

pub fn symbol_search_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture(data_dir, cx);
    shell.update(cx, |shell, cx| shell.fixture_symbol_search(window, cx));
    shell
}

pub fn definition_search_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture(data_dir, cx);
    shell.update(cx, |shell, cx| shell.fixture_definition_search(window, cx));
    shell
}

pub fn file_outline_fixture(cx: &mut App) -> Entity<crate::files::FilesSurface> {
    let state = cx.new(|_| crate::state::AppState::new());
    let file = cx.new(|cx| crate::files::FilesSurface::new_editor(state, "fixture".into(), "src/review.rs".into(), false, 1000, 13.0, false, false, cx));
    file.update(cx, |file, cx| file.fixture_file_outline(cx));
    file
}

pub fn file_blame_fixture(cx: &mut App) -> Entity<crate::files::FilesSurface> {
    let state = cx.new(|_| crate::state::AppState::new());
    let file = cx.new(|cx| crate::files::FilesSurface::new_editor(state, "fixture".into(), "src/review.rs".into(), false, 1000, 13.0, false, false, cx));
    file.update(cx, |file, cx| file.fixture_file_blame(cx));
    file
}

/// Construct the walkthrough test fixture using the production view.
pub fn walkthrough_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    crate::changes::walkthrough::snapshot_fixture(cx)
}

/// Construct the walkthrough with the populated diff used by the preview.
pub fn populated_walkthrough_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    crate::changes::walkthrough::snapshot_fixture_with_changes(true, cx)
}

/// Construct the Changes pane with its file tree expanded or collapsed.
pub fn changes_fixture(collapsed: bool, focused: bool, window: &mut Window, cx: &mut App) -> Entity<crate::changes::Changes> {
    let changes = crate::changes::snapshot_populated_changes(cx);
    if collapsed {
        changes.update(cx, |changes, cx| changes.collapse_snapshot_file_tree(cx));
    }
    if focused { changes.update(cx, |changes, cx| changes.focus_snapshot_file_tree(window, cx)); }
    changes
}

pub fn scope_map_fixture(cx: &mut App) -> Entity<crate::changes::Changes> {
    let changes = crate::changes::snapshot_populated_changes(cx);
    changes.update(cx, |changes, cx| changes.prepare_scope_map_snapshot(cx));
    changes
}

/// The Changes pane of a re-reviewed PR: the file list's "Changed since you
/// reviewed" group and header count, and (`since`) the "Since abc1234" view.
pub fn changes_rereview_fixture(since: bool, cx: &mut App) -> Entity<crate::changes::Changes> {
    crate::changes::snapshot_rereview_changes(since, cx)
}

/// Construct the offline shell used by the chat preview and gallery.
pub fn chat_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    if std::env::var_os("MAST_PREVIEW_REVIEW_LAUNCH").is_none() {
        return chat_fixture_with(data_dir, |_, _| {}, cx);
    }
    let shell = chat_fixture_with(data_dir, |state, _| {
        let mut snapshot = crate::work_outline::store::fixture_snapshot("fixture-space");
        snapshot.space_settings.pr_review_launch = Some(review_launch_defaults_fixture());
        state.set_work_outline_for_test(snapshot);
    }, cx);
    shell.update(cx, |shell, cx| {
        let target = mast_proto::ReviewTarget::Branch {
            repo: Some("example/project".into()),
            checkout_path: Some("/fixture/project/worktree".into()),
            branch: Some("feature/review-launch".into()),
            base_ref: Some("main".into()),
            base_sha: Some("a".repeat(40)),
            head_sha: "b".repeat(40),
        };
        shell.open_start_chat_for_branch_review("fixture-space".into(), None, target, cx).unwrap();
        shell.toggle_start_chat_merge_gate(cx);
    });
    shell
}

fn review_launch_defaults_fixture() -> mast_proto::PrReviewLaunchDefaults {
    mast_proto::PrReviewLaunchDefaults {
        agent: Some("pr-review".into()),
        harness: Some(mast_proto::HarnessId::Codex),
        draft_model: Some("gpt-6-luna".into()),
        gate_model: Some("gpt-6.2-sol".into()),
    }
}

/// The Mast Manager's slot states for previews: `on` and `hover` hold a
/// Space-less chat with a recent digest, `off` turns it off, `none` leaves
/// it on with no chat.
fn preview_mast_manager(
    state: &mut crate::state::AppState,
    variant: &str,
    harness: &str,
    model: &str,
) {
    let held = matches!(variant, "on" | "info" | "current");
    if held {
        let at = chrono::Utc::now() - chrono::Duration::minutes(4);
        state.chats.push(serde_json::from_value(serde_json::json!({
            "id": "fixture-mast-manager", "deviceId": "local", "title": "Cross-Space status",
            "archived": false, "createdAt": "2026-09-08T00:00:00Z",
            "lastMessageAt": at.to_rfc3339(),
            "lastMessagePreview": "Release 0.3.2 waits on two reviews, C2 and C3. Harbor is still stuck: the checkout migration needs the staging key, which only you can supply.",
            "config": {"harness": harness, "model": model, "reasoning": "high", "sandbox": "read-only"}
        })).expect("Mast Manager chat fixture"));
    }
    let assistant = held.then(|| {
        mast_proto::PersonalAssistant::for_chat(state.chats.last().expect("held chat"), 0)
    });
    state.personal_assistant.apply(mast_proto::PersonalAssistantReply {
        assistant,
        enabled: Some(variant != "off"),
    });
    if variant == "current" {
        // The held chat is the open chat: the slot shows "Mast Manager · Current".
        state.selected_chat = Some("fixture-mast-manager".into());
    }
}

/// [`chat_fixture`] with extra state applied before the shell is built.
fn chat_fixture_with(
    data_dir: PathBuf,
    edit: impl FnOnce(&mut crate::state::AppState, &mut gpui::Context<crate::state::AppState>),
    cx: &mut App,
) -> Entity<crate::shell::Shell> {
    let codex = std::env::var("MAST_PREVIEW_HARNESS").is_ok_and(|value| value == "codex");
    let (harness, model) = if codex { ("codex", "gpt-6-astra") } else { ("claude-code", "Claude Opus 5.5 — Extended reasoning") };
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
        state.local_device_id = Some("local".into());
        state.selected_chat = Some("fixture-chat".into());
        state.selected_space = Some("fixture-space".into());
        state.auto_selected = true;
        state.chats_synced = true;
        state.spaces_synced = true;
        state.spaces = vec![serde_json::from_value(serde_json::json!({"id":"fixture-space","deviceId":"local","path":"/fixture/project","createdAt":"2026-09-08T00:00:00Z"})).unwrap()];
        state.chats = [("chat-api", "API coordinator", None), ("chat-auth", "Auth worker", Some("chat-api"))]
            .into_iter().map(|(id, title, parent)| serde_json::from_value(serde_json::json!({
                "id":id, "deviceId":"local", "spaceId":"fixture-space", "title":title,
                "parentChatId":parent, "archived":false, "createdAt":"2026-09-08T00:00:00Z"
            })).unwrap()).collect();
        state.chats = [
            ("fixture-chat", "Review the workspace"),
            ("fixture-design", "Design review"),
            ("fixture-tests", "Verify the changes"),
        ].into_iter().map(|(id, title)| serde_json::from_value(serde_json::json!({"id":id,"deviceId":"local","spaceId":"fixture-space","title":title,"archived":false,"createdAt":"2026-09-08T00:00:00Z","config":{"harness":harness,"model":model,"reasoning":"high","sandbox":"workspace-write"}})).unwrap()).collect();
        if std::env::var_os("MAST_PREVIEW_ROLE_STRIPES").is_some() {
            // The Outline fixture's chats, so its Worker and Coordinator rows are live.
            for (id, title) in [("chat-api", "API worker"), ("chat-auth", "Auth worker"), ("chat-ui", "UI coordinator")] {
                state.chats.push(serde_json::from_value(serde_json::json!({"id":id,"deviceId":"local","spaceId":"fixture-space","title":title,"archived":false,"createdAt":"2026-09-08T00:00:00Z","config":{"harness":harness,"model":model,"reasoning":"high","sandbox":"workspace-write"}})).unwrap());
            }
        }
        if std::env::var_os("MAST_PREVIEW_ASSISTANT").is_some() {
            // Two runs of one scheduled task; the older one is designated and
            // the section shows the newer.
            for (id, title, created) in [("fixture-assistant-old", "Daily briefing (yesterday)", 1_i64), ("fixture-assistant", "Daily briefing assistant", 2)] {
                state.chats.push(serde_json::from_value(serde_json::json!({"id":id,"deviceId":"local","spaceId":"fixture-space","title":title,"archived":false,"createdAt":"2026-09-08T00:00:00Z","config":{"harness":harness,"model":model,"reasoning":"high","sandbox":"workspace-write"},"scheduledTaskInfo":{"taskId":"fixture-briefing","taskName":"Daily briefing","runId":id,"sessionCreatedAt":created}})).unwrap());
            }
            let designated = mast_proto::PersonalAssistant::for_chat(&state.chats[state.chats.len() - 2], 0);
            state.personal_assistant.apply(mast_proto::PersonalAssistantReply { assistant: Some(designated), enabled: None });
        }
        if let Ok(variant) = std::env::var("MAST_PREVIEW_MAST_MANAGER") {
            preview_mast_manager(&mut state, &variant, harness, model);
        }
        if std::env::var_os("MAST_PREVIEW_ATTENTION_CHIPS").is_some() {
            let now = chrono::Utc::now();
            state
                .chats
                .iter_mut()
                .find(|chat| chat.id == "fixture-tests")
                .unwrap()
                .last_message_at = Some(now);
            for (id, status) in [
                ("fixture-design", mast_proto::SessionStatus::AwaitingInput),
                ("fixture-tests", mast_proto::SessionStatus::Errored),
            ] {
                state.sessions.push(mast_proto::Session {
                    chat_id: id.into(),
                    device_id: "local".into(),
                    status,
                    started_at: None,
                    updated_at: now,
                    last_completed_turn: None,
                    awaiting_input: None,
                    last_turn_tool_failures: None,
                    todo_progress: None, job_wait: None,
                });
            }
        }
        preview_chat_outline(&mut state);
        if std::env::var_os("MAST_PREVIEW_CODE_REF").is_some() {
            state.add_code_ref("fixture-chat", crate::code_ref::StagedCodeRef {
                id: "fixture-reference".into(),
                reference: mast_proto::CodeRef {
                    version: 1,
                    location: mast_proto::CodeRefLocation { repo_id: "fixture-repo".into(), worktree_id: None, repo_root: None, path: "src/review.rs".into() },
                    kind: mast_proto::CodeRefKind::Lines,
                    range: Some(mast_proto::CodeRefRange { start_line: 88, end_line: 112 }),
                    symbol: None,
                    at: mast_proto::CodeRefRevision::WorkingTree { working_tree: true, content_hash: "fixture".into() },
                },
                snippet: "fn review() {}".into(),
            });
        }
        state
    });
    state.update(cx, |state, cx| {
        let review_text = crate::code_ref::with_code_refs("Review the sidebar spacing.", state.code_refs("fixture-chat"));
        state.receive_transcript_frame(mast_doc::TranscriptFrame::Reset { reset: serde_json::from_value(serde_json::json!([
            {"id":"user","role":"user","parts":[{"id":"text","kind":"text","text":review_text}],"createdAt":1788900000000_i64,"deviceId":"local"},
            {"id":"assistant","role":"assistant","parts":[{"id":"text","kind":"text","text":"I inspected the layout.\n\nThe controls now align with their captions.\n\n- The model name stays visible.\n- The attachment has one border.\n\n```rust\nfn validate_layout() {\n    assert!(controls_align());\n}\n```"},{"id":"tool","kind":"tool","call":{"kind":"exec","command":"cargo test"},"resolved":true,"output":"Tests passed"},{"id":"tool2","kind":"tool","call":{"kind":"exec","command":"git diff --stat"},"resolved":true,"output":"Three files changed"},{"id":"next","kind":"text","text":"I checked the resulting changes. The transcript keeps this longer explanation within a comfortable reading width, even when the window becomes narrow.\n\n- The first list item has enough text to wrap onto another line while keeping its continuation aligned with the beginning of the item.\n- The second item shares the same indentation."},{"id":"tool3","kind":"tool","call":{"kind":"exec","command":"cargo check"},"resolved":true,"output":"Check passed"},{"id":"tool4","kind":"tool","call":{"kind":"exec","command":"cargo fmt --check"},"resolved":true,"output":"Formatting passed"}],"createdAt":1788900001000_i64,"deviceId":"local","status":"complete"}
        ])).unwrap() }, cx).unwrap();
        if std::env::var_os("MAST_PREVIEW_CODE_REF").is_some() {
            let text = crate::code_ref::with_code_refs("Review these lines.", state.code_refs("fixture-chat"));
            let entry = serde_json::from_value(serde_json::json!({"id":"reference-user","role":"user","parts":[{"id":"text","kind":"text","text":text}],"createdAt":1788900002000_i64,"deviceId":"local"})).unwrap();
            state.receive_transcript_frame(mast_doc::TranscriptFrame::Delta { upsert: vec![mast_doc::TranscriptUpsert { after: Some("assistant".into()), entry }], append: Vec::new(), remove: Vec::new(), count: 3 }, cx).ok();
        }
        if std::env::var_os("MAST_PREVIEW_RETRY").is_some() {
            state.sessions.push(serde_json::from_value(serde_json::json!({
                "chatId": "fixture-chat", "deviceId": "local", "status": "errored",
                "updatedAt": "2026-09-08T00:00:00Z"
            })).unwrap());
            state.receive_transcript_frame(mast_doc::TranscriptFrame::Reset { reset: serde_json::from_value(serde_json::json!([
                {"id":"user","role":"user","parts":[{"id":"text","kind":"text","text":"Review the sidebar spacing."}],"createdAt":1788900000000_i64,"deviceId":"local"},
                {"id":"failure","role":"assistant","parts":[{"id":"error","kind":"error","message":"The service is overloaded. Please try again."}],"createdAt":1788900001000_i64,"deviceId":"local","status":"complete"}
            ])).unwrap() }, cx).unwrap();
        }
        if std::env::var_os("MAST_PREVIEW_ITEM_PRS").is_some() {
            for chat in state.chats.iter_mut().filter(|chat| chat.id == "fixture-chat") {
                chat.linked_pr_url = Some("https://github.com/acme/app/pull/8".into());
            }
        }
        if std::env::var_os("MAST_PREVIEW_SUBAGENTS").is_some() {
            let spawn = |id: &str, description: &str, status: &str| serde_json::json!({"id":id,"kind":"tool","call":{"kind":"unknown","name":format!("Agent: {description}"),"input":{"description":description}},"resolved":true,"subagentRef":format!("fixture-chat--sub--{id}"),"subagentStatus":status});
            state.receive_transcript_frame(mast_doc::TranscriptFrame::Reset { reset: serde_json::from_value(serde_json::json!([
                {"id":"user","role":"user","parts":[{"id":"text","kind":"text","text":"Review the sidebar spacing."}],"createdAt":1788900000000_i64,"deviceId":"local"},
                {"id":"assistant","role":"assistant","parts":[{"id":"text","kind":"text","text":"I'll split the review across subagents."},spawn("a1","Audit the sidebar layout","running"),spawn("a2","Check the theme contrast","running"),spawn("a3","List the changed files","done")],"createdAt":1788900001000_i64,"deviceId":"local","status":"streaming"}
            ])).unwrap() }, cx).unwrap();
        }
        edit(state, cx);
    });
    let boot = crate::EngineBootConfig {
        data_dir,
        ipc_port: 0,
        edge_url: String::new(),
        edge_token: None,
        org_id: None,
        workos_client_id: None,
        default_harness: mast_proto::HarnessId::Mock,
    };
    let shell = cx.new(|cx| {
        let mut shell = crate::shell::Shell::new(state, boot, cx);
        shell.fixture_snapshot_ready();
        shell.fixture_snapshot_attachment(
            include_bytes!("../assets/dock/mast-icon-ready.png").to_vec(),
            cx,
        );
        shell
    });
    shell.update(cx, |shell, cx| {
        shell.fixture_snapshot_item_panel(cx);
        if std::env::var_os("MAST_PREVIEW_SETTINGS_TAB").is_some() {
            shell.fixture_snapshot_settings_tab(cx);
        }
        // `MAST_PREVIEW_CHAT_INFO=1`: the header's Chat info card open.
        if std::env::var_os("MAST_PREVIEW_CHAT_INFO").is_some() {
            shell.open_chat_info(cx);
        }
        shell.fixture_snapshot_expand_tool_group(cx);
        if std::env::var_os("MAST_PREVIEW_CODE_REF").is_some() { shell.fixture_changed_code_ref(cx); }
        // A second chat opened beside the main one (⌘↩ on a chat).
        if let Ok(chat_id) = std::env::var("MAST_PREVIEW_PEER_CHAT") { shell.open_chat_beside(chat_id, cx); }
        if std::env::var("MAST_OPEN_DIALOG").is_ok_and(|value| value == "model") {
            shell.fixture_snapshot_model_catalog(cx);
        }
    });
    shell
}

/// Rows read back from real engine stores (see the headless UI driver).
pub struct WorldRows {
    pub spaces: Vec<mast_proto::Space>,
    pub chats: Vec<mast_proto::Chat>,
    pub outline: mast_proto::WorkOutlineSnapshot,
    pub selected_chat: Option<String>,
    /// `SessionMessageEntry` wire values for the selected chat.
    pub transcript: Vec<serde_json::Value>,
}

/// Shell whose state is filled from [`WorldRows`] before the shell exists, the
/// same way [`chat_fixture`] does. The engine is not booted here: attaching
/// fires the shell's state observer, which panics ("Leases must be ended")
/// while the window is still being created. Call [`world_boot_engine`] once
/// `open_window` has returned and the first frame has drawn.
pub fn world_shell(data_dir: PathBuf, rows: WorldRows, cx: &mut App) -> Entity<crate::shell::Shell> {
    // A real engine runs behind this shell; keep it off the host's Dock and menu bar.
    crate::status_light::NATIVE_CHROME_SUPPRESSED.store(true, std::sync::atomic::Ordering::Relaxed);
    let selected = rows.selected_chat.clone();
    let selected_space = selected
        .as_ref()
        .and_then(|id| rows.chats.iter().find(|chat| &chat.id == id))
        .and_then(|chat| chat.space_id.clone());
    let transcript = rows.transcript;
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
        state.local_device_id = rows.chats.first().map(|chat| chat.device_id.clone());
        state.selected_chat = selected;
        state.selected_space = selected_space;
        state.auto_selected = true;
        state.chats_synced = true;
        state.spaces_synced = true;
        state.spaces = rows.spaces;
        state.chats = rows.chats;
        state.set_work_outline_for_test(rows.outline);
        state
    });
    state.update(cx, |state, cx| {
        if state.selected_chat.is_some()
            && let Ok(reset) = serde_json::from_value(serde_json::Value::Array(transcript)) {
                state.receive_transcript_frame(mast_doc::TranscriptFrame::Reset { reset }, cx).ok();
            }
    });
    let boot = crate::EngineBootConfig {
        data_dir,
        ipc_port: 0,
        edge_url: String::new(),
        edge_token: None,
        org_id: None,
        // Without a WorkOS client the engine picks the Development profile and
        // never sees the stores the world was written to; with one and no
        // saved session it opens the Local profile, as an installed app does.
        workos_client_id: Some("mast-ui-driver".into()),
        default_harness: mast_proto::HarnessId::Mock,
    };
    cx.new(|cx| {
        let mut shell = crate::shell::Shell::new(state, boot, cx);
        shell.fixture_snapshot_ready();
        shell
    })
}

/// Boot the real in-process engine behind a [`world_shell`] on its data dir.
/// Only valid after the window exists and has drawn.
pub fn world_boot_engine(shell: &Entity<crate::shell::Shell>, cx: &mut App) {
    let (state, boot) = shell.read(cx).fixture_boot_params();
    crate::state::AppState::bootstrap(state, boot, cx);
}

/// Boot the scheduled-pins fixture without a daemon or a shared engine executor.
#[cfg(feature = "ui-driver")]
pub fn world_boot_restartable_engine(shell: &Entity<crate::shell::Shell>, cx: &mut App) {
    let (state, boot) = shell.read(cx).fixture_boot_params();
    crate::state::AppState::bootstrap_driver(state, boot, cx);
}

/// Wait for the live sidebar preferences frame, even when its pins are empty.
#[cfg(feature = "ui-driver")]
pub fn world_sidebar_preferences_observed(shell: &Entity<crate::shell::Shell>, cx: &App) -> bool {
    let (state, _) = shell.read(cx).fixture_boot_params();
    state.read(cx).sidebar_preferences_observed
}

/// The isolated engine attached when a fixture restart began.
#[cfg(feature = "ui-driver")]
#[derive(Clone)]
pub struct WorldRestart(crate::state::EngineHandle);

/// Freeze new pin edits and capture the engine that must acknowledge the queue.
#[cfg(feature = "ui-driver")]
pub fn world_begin_restart(
    shell: &Entity<crate::shell::Shell>,
    cx: &mut App,
) -> Result<WorldRestart, String> {
    let restart = world_restart_owner(shell, cx)?;
    shell.update(cx, |shell, _| shell.fixture_freeze_pin_writes(true));
    Ok(restart)
}

#[cfg(feature = "ui-driver")]
pub fn world_restart_owner(
    shell: &Entity<crate::shell::Shell>,
    cx: &App,
) -> Result<WorldRestart, String> {
    let (state, _) = shell.read(cx).fixture_boot_params();
    let handle = state
        .read(cx)
        .engine()
        .cloned()
        .ok_or("engine is not attached")?;
    if !handle.owns_driver_engine() {
        return Err("the driver does not own an isolated engine".into());
    }
    Ok(WorldRestart(handle))
}

/// A rejected or timed-out UI drain leaves the current session available.
#[cfg(feature = "ui-driver")]
pub fn world_cancel_restart(shell: &Entity<crate::shell::Shell>, cx: &mut App) {
    shell.update(cx, |shell, _| shell.fixture_freeze_pin_writes(false));
}

#[cfg(feature = "ui-driver")]
impl WorldRestart {
    pub fn same_engine(&self, other: &Self) -> bool {
        self.0.same_driver_connection(&other.0)
    }

    pub fn rpc(&self) -> &mast_rpc::RpcClient {
        self.0.client()
    }

    pub fn pin_writes_pending(
        &self,
        shell: &Entity<crate::shell::Shell>,
        cx: &App,
    ) -> Result<bool, String> {
        let shell = shell.read(cx);
        let (state, _) = shell.fixture_boot_params();
        if !state
            .read(cx)
            .engine()
            .is_some_and(|engine| self.0.same_driver_connection(engine))
        {
            return Err("engine attachment changed during restart".into());
        }
        shell.fixture_pin_writes_pending()
    }

    pub async fn shutdown(self) -> Result<(), String> {
        self.shutdown_with_progress(|_| {}).await
    }

    pub async fn shutdown_with_progress(
        self,
        progress: impl Fn(&'static str) + Send + 'static,
    ) -> Result<(), String> {
        self.0.shutdown_for_restart(progress).await
    }
}

/// Connection, chat count, selection and splash state of a [`world_shell`].
pub fn world_status(shell: &Entity<crate::shell::Shell>, cx: &App) -> String {
    shell.read(cx).fixture_status(cx)
}

/// Driver-only handle to the live embedded engine behind [`world_shell`], for
/// exercising agent-tool RPCs (such as `artifact_render_check`) end to end.
#[cfg(feature = "ui-driver")]
#[derive(Clone)]
pub struct WorldEngine(crate::state::EngineHandle);

#[cfg(feature = "ui-driver")]
impl WorldEngine {
    pub fn rpc(&self) -> &mast_rpc::RpcClient {
        self.0.client()
    }

    pub async fn mint_agent_token(
        &self,
        chat_id: &str,
        run_id: &str,
        space_id: &str,
    ) -> Result<mast_engine::agent_tools::AgentTokenLease, String> {
        self.0.driver_mint_agent_token(chat_id, run_id, space_id).await
    }

    pub async fn render_subscriber_count(&self) -> Result<usize, String> {
        self.0.driver_render_subscriber_count().await
    }
}

#[cfg(feature = "ui-driver")]
pub fn world_engine(shell: &Entity<crate::shell::Shell>, cx: &App) -> Result<WorldEngine, String> {
    let (state, _) = shell.read(cx).fixture_boot_params();
    let handle = state
        .read(cx)
        .engine()
        .cloned()
        .ok_or("engine is not attached")?;
    Ok(WorldEngine(handle))
}

#[cfg(feature = "ui-driver")]
struct DriverArtifactRenderer;

#[cfg(feature = "ui-driver")]
impl crate::artifacts::render_check::ArtifactRenderer for DriverArtifactRenderer {
    fn render(
        &self,
        document: String,
        viewport: mast_proto::ArtifactViewport,
        _cx: &mut gpui::AsyncApp,
    ) -> crate::artifacts::render_check::RenderFuture {
        // Minimal valid 1x1 transparent PNG so engine screenshot writing and
        // header validation run end to end inside a display-free sandbox.
        const TINY_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let warnings = if document.contains("MAST_OVERFLOW_TEST") {
            (0..25)
                .map(|i| format!("synthetic warning {i:02}: {}", "w".repeat(240)))
                .collect()
        } else {
            vec!["driver synthetic render ok".to_owned()]
        };
        let output = crate::artifacts::render_check::RenderOutput {
            png: Some(TINY_PNG.to_vec()),
            report: Some(crate::artifacts::document::ProbeReport {
                warnings,
                content_height: Some(viewport.height),
                ..Default::default()
            }),
        };
        Box::pin(async move { Ok(output) })
    }
}

#[cfg(feature = "ui-driver")]
pub fn world_stop_artifact_render_executor(shell: &Entity<crate::shell::Shell>, cx: &mut App) {
    let (state, _) = shell.read(cx).fixture_boot_params();
    state.update(cx, |state, _| state.stop_artifact_render_executor());
}

/// Replace the UI's offscreen renderer with a deterministic display-free
/// renderer on the live `WatchArtifactRenderRequests` loop so sandboxed
/// `ui-driver` scenarios can exercise `artifact_render_check` end to end.
#[cfg(feature = "ui-driver")]
pub fn world_install_driver_artifact_renderer(
    shell: &Entity<crate::shell::Shell>,
    cx: &mut App,
) -> Result<(), String> {
    let (state, _) = shell.read(cx).fixture_boot_params();
    let handle = state
        .read(cx)
        .engine()
        .cloned()
        .ok_or("engine is not attached")?;
    state.update(cx, |state, cx| {
        state.start_artifact_render_executor(
            handle,
            Some(std::rc::Rc::new(DriverArtifactRenderer)),
            crate::artifacts::render_check::RenderConfig::default(),
            cx,
        );
    });
    Ok(())
}

/// Construct the chat fixture with its hand-off dialog open.
pub fn handoff_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture(data_dir, cx);
    shell.update(cx, |shell, cx| shell.fixture_snapshot_hand_off(cx));
    shell
}

/// The titlebar popover with the Space Builds panel: one running build, two queued, a recent pass
/// and a recent failure whose log is open. The sidebar rows carry the same queue state.
pub fn builds_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    builds_fixture_with(data_dir, |_| {}, window, cx)
}

fn builds_fixture_with(
    data_dir: PathBuf,
    extra: impl FnOnce(&mut crate::state::AppState),
    window: &mut Window,
    cx: &mut App,
) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(
        data_dir,
        |state, _| {
            let now = chrono::Utc::now().timestamp_millis();
            let job = |id: &str, chat: &str, label: &str, state: mast_proto::BuildJobState, age_secs: i64| mast_proto::BuildJobView {
                job_id: id.into(),
                space_id: "fixture-space".into(),
                chat_id: chat.into(),
                device_id: "local".into(),
                argv: vec!["cargo".into(), "test".into(), "-p".into(), label.into()],
                state,
                created_at: now - age_secs * 1000,
                ..Default::default()
            };
            let mut running = job("job-1", "fixture-design", "mast-ui", mast_proto::BuildJobState::Running, 200);
            running.label = Some("cargo test -p mast-ui --lib build_watch".into());
            running.started_at = Some(now - 192_000);
            let mut first = job("job-2", "fixture-tests", "mast-engine", mast_proto::BuildJobState::Queued, 95);
            first.position = Some(1);
            let mut second = job("job-3", "fixture-chat", "mast-rpc", mast_proto::BuildJobState::Queued, 40);
            second.position = Some(2);
            let mut passed = job("job-4", "fixture-chat", "mast-proto", mast_proto::BuildJobState::Succeeded, 900);
            passed.started_at = Some(now - 880_000);
            passed.finished_at = Some(now - 640_000);
            passed.exit_code = Some(0);
            let mut failed = job("job-5", "fixture-tests", "mast-engine", mast_proto::BuildJobState::Failed, 1500);
            failed.started_at = Some(now - 1_400_000);
            failed.finished_at = Some(now - 1_190_000);
            failed.exit_code = Some(101);
            failed.summary = Some("error[E0308]: mismatched types in crates/engine/src/rpc.rs".into());
            state.set_test_build_jobs(mast_proto::BuildJobsSnapshot {
                space_id: "fixture-space".into(),
                jobs: vec![running, first, second, passed, failed],
                quiet_window_active: false,
            });
            extra(state);
        },
        cx,
    );
    shell.update(cx, |shell, cx| shell.fixture_snapshot_builds(window, cx));
    shell
}

/// The command palette searching "review": actions, chats and the Items &
/// artifacts group (the review-queue artifact), with the Guided key legend.
pub fn palette_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(
        data_dir,
        |state, _| state.set_test_artifacts(artifact_list_fixture("fixture-space", "api")),
        cx,
    );
    shell.update(cx, |shell, cx| shell.fixture_snapshot_palette(window, cx));
    shell
}

/// The running chats popover with a full list (R24 review): the Builds block,
/// twelve working chats and, in Guided, the Running explainer and the Status
/// strip, so a preview shows whether the hints and the strip stay on screen
/// in a 900 px window.
pub fn running_full_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    builds_fixture_with(
        data_dir,
        |state| {
            let now = chrono::Utc::now();
            for n in 1..=12 {
                let id = format!("fixture-running-{n}");
                state.chats.push(serde_json::from_value(serde_json::json!({"id":id,"deviceId":"local","spaceId":"fixture-space","title":format!("Worker {n}: refresh the outline rows"),"archived":false,"createdAt":"2026-09-08T00:00:00Z"})).unwrap());
                state.sessions.push(mast_proto::Session {
                    chat_id: id,
                    device_id: "local".into(),
                    status: mast_proto::SessionStatus::Working,
                    started_at: Some(now - chrono::Duration::minutes(n)),
                    updated_at: now,
                    last_completed_turn: None,
                    awaiting_input: None,
                    last_turn_tool_failures: None,
                    todo_progress: None, job_wait: None,
                });
            }
        },
        window,
        cx,
    )
}

/// `running_full_fixture` with the popover's body scrolled to its end: the
/// end of the chat list and, in Guided, the Status strip.
pub fn running_full_end_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = running_full_fixture(data_dir, window, cx);
    shell.update(cx, |shell, _| shell.fixture_snapshot_running_end());
    shell
}

/// Construct an artifact pane with local, in-memory fixture content.
pub fn artifact_fixture(window: &mut Window, cx: &mut App) -> Entity<impl Render + use<>> {
    crate::artifacts::tab::snapshot_fixture(window, cx)
}

struct OutlineFixture {
    outline: Entity<crate::work_outline::outline_view::OutlineView>,
    details: Entity<crate::work_outline::details_panel::WorkItemDetails>,
    _shell: Entity<crate::shell::Shell>,
}

struct SpaceSettingsFixture {
    details: Entity<crate::work_outline::details_panel::WorkItemDetails>,
    _shell: Entity<crate::shell::Shell>,
}

impl gpui::Render for SpaceSettingsFixture {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{div, prelude::*};
        div().size_full().child(self.details.clone())
    }
}

pub fn space_settings_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    let mut snapshot = outline_with_requests("s1");
    snapshot.space_settings.worker_worktrees = true;
    snapshot.space_settings.merged_pr_completion = Some(mast_proto::work_outline::MergedPrCompletion::Ask);
    snapshot.space_settings.archive_workers_after_days = Some(3);
    if std::env::var_os("MAST_PREVIEW_REVIEW_LAUNCH").is_some() {
        snapshot.space_settings.pr_review_launch = Some(review_launch_defaults_fixture());
    }
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
        state.selected_space = Some("s1".into());
        state.spaces = vec![serde_json::from_value(serde_json::json!({"id":"s1","deviceId":"local","path":"/fixture/project","name":"Project","createdAt":"2026-09-08T00:00:00Z"})).unwrap()];
        state.linear.accounts = Some(Vec::new());
        state.set_work_outline_for_test(snapshot.clone());
        state
    });
    let boot = crate::EngineBootConfig { data_dir, ipc_port: 0, edge_url: String::new(), edge_token: None,
        org_id: None, workos_client_id: None, default_harness: mast_proto::HarnessId::Mock };
    let shell = cx.new(|cx| crate::shell::Shell::new(state.clone(), boot, cx));
    let details = cx.new(|cx| crate::work_outline::details_panel::WorkItemDetails::new(
        state, shell.downgrade(), "s1".into(), "".into(), cx));
    details.update(cx, |details, cx| {
        details.set_data(Some(Arc::new(snapshot)), Arc::new(Vec::new()));
        if let Some(mode) = std::env::var_os("MAST_PREVIEW_CONTEXT_PROFILES") {
            let open_editor = mode.to_string_lossy() == "editing";
            details.set_preview_context_profile(context_profile_preview_files("s1"), open_editor, cx);
        }
    });
    cx.new(|_| SpaceSettingsFixture { details, _shell: shell })
}

fn context_profile_preview_files(space_id: &str) -> mast_proto::context_profile::SpaceContextProfileFiles {
    let agents_md = "\
# Mast Space
<!-- mast: roles=worker,verifier,reviewer,coordinator,lead,manager priority=high -->
Mast is a Rust and GPUI desktop app for coding agents. Stay within owned paths and preserve parentless chat behavior on autonomous-only changes.

## Git and worktrees
<!-- mast: roles=worker,verifier,coordinator,lead priority=high -->
Branch from the assigned base. Call `bind_chat_worktree` with the absolute root after creating or resuming a worktree. Keep commits scoped and free of agent attribution.

## Desktop Cargo
<!-- mast: roles=worker,verifier,coordinator,lead priority=high -->
Run Cargo on desktop slots assigned by the Work Outline. Use `scripts/remote-cargo.sh start --admit` for manual runs. Check `df -h .` first, aim for 50 GiB free, and hold new Cargo work below 15 GiB.

## Review
<!-- mast: roles=reviewer priority=high -->
Review the exact candidate against its assigned base. Cite file and line, triggering scenario, and expected behavior. Record the verdict with both SHAs.

## Coordination
<!-- mast: roles=coordinator,lead,manager priority=high -->
Use one worker chat per item. Follow active dispatch and quota rules. Update state docs before `hand_off_orchestrator` and leave running jobs in place.

## Repository map
<!-- mast: roles=worker,verifier,reviewer tiers=2,3 priority=low -->
`crates/proto` owns wire types, `crates/engine` owns RPC and state, `crates/harness` owns provider adapters, and `crates/mcp` owns tool catalogs.
"
    .to_owned();
    let context_toml = "\
[profile.default]
budget_tokens = 800

[profile.worker]
capabilities = [\"shell\", \"edit\", \"search\"]
settings_sources = [\"project\", \"local\"]
memory_index = \"off\"

[profile.interactive]
deliver = false

[profile.title]
deliver = false
"
    .to_owned();
    mast_proto::context_profile::SpaceContextProfileFiles {
        space_id: space_id.to_owned(),
        agents_md,
        agents_exists: true,
        agents_hash: Some("preview-agents-hash".into()),
        context_toml,
        context_toml_exists: true,
        context_toml_hash: Some("preview-toml-hash".into()),
        diagnostics: Vec::new(),
        ..Default::default()
    }
}

/// Offline Overview with its outline toolbar visible.
pub fn overview_fixture(cx: &mut App) -> Entity<crate::overview::Overview> {
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
        state.local_device_id = Some("local".into());
        state.spaces = vec![serde_json::from_value(serde_json::json!({"id":"fixture-space","deviceId":"local","path":"/fixture/project","createdAt":"2026-09-08T00:00:00Z"})).unwrap()];
        state
    });
    let transcript = cx.new(|cx| crate::transcript::Transcript::new(state.clone(), cx));
    let composer = cx.new(|cx| crate::composer::Composer::new(state.clone(), cx));
    let overview = cx.new(|cx| {
        crate::overview::Overview::new(
            state,
            gpui::WeakEntity::new_invalid(),
            transcript,
            composer,
            cx,
        )
    });
    overview.update(cx, |overview, cx| overview.show_snapshot_outline(cx));
    overview
}

/// Offline Overview with an in-memory Linear panel, without network requests.
pub fn linear_overview_fixture(cx: &mut App) -> Entity<crate::overview::Overview> {
    let overview = overview_fixture(cx);
    overview.update(cx, |overview, cx| overview.show_snapshot_linear(cx));
    overview
}

/// Linear settings with in-memory account metadata and no RPC.
pub fn linear_settings_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.linear.status = Some(Ok(mast_proto::linear::LinearConnectionStatus {
            configured: true,
            source: mast_proto::linear::LinearKeySource::Keychain,
            ..Default::default()
        }));
        state.linear.accounts = Some(vec![
            mast_proto::linear::LinearAccount { id: "default".into(), label: "Default".into(), key_set: true },
            mast_proto::linear::LinearAccount { id: "personal".into(), label: "Personal".into(), key_set: true },
        ]);
        state
    });
    cx.new(|cx| crate::linear::settings_page::LinearSettingsPage::offline_fixture(state, cx))
}

/// Offline Scheduled tasks editor for a new task on a current device.
pub fn scheduled_task_editor_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.devices.push(
            serde_json::from_value(serde_json::json!({
                "id": "local", "name": "This Mac", "platform": "macos",
                "capabilities": [
                    mast_proto::capabilities::SCHEDULED_TASK_WORK_ITEM_V1,
                    mast_proto::capabilities::SCHEDULED_TASK_OUTPUT_V1,
                    mast_proto::capabilities::SCHEDULED_TASK_AFTER_SUCCESS_V1,
                    mast_proto::capabilities::SCHEDULED_TASK_STANDING_CHAT_V1,
                    mast_proto::capabilities::SCHEDULED_TASK_NOTION_WRITES_V1,
                ],
            }))
            .unwrap(),
        );
        state
    });
    // The editor is the side pane; the preview frame is tall enough to show
    // it down to Save and the run history.
    cx.new(|cx| crate::scheduled_tasks::ScheduledTasksPage::offline_editor_fixture(state, cx))
}

/// Offline Scheduled tasks list on a current device, with the briefing index switch on.
pub fn scheduled_tasks_briefing_index_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.devices.push(
            serde_json::from_value(serde_json::json!({
                "id": "local", "name": "This Mac", "platform": "macos",
                "capabilities": [
                    mast_proto::capabilities::SCHEDULED_TASK_WORK_ITEM_V1,
                    mast_proto::capabilities::SCHEDULED_TASK_OUTPUT_V1,
                    mast_proto::capabilities::BRIEFING_READ_V1,
                ],
            }))
            .unwrap(),
        );
        state
    });
    cx.new(|cx| crate::scheduled_tasks::ScheduledTasksPage::offline_list_fixture(state, cx))
}

/// Offline Scheduled page: five tasks in every state, Morning briefing open
/// in the definition pane (R16, mockup 07-scheduled).
pub fn scheduled_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.devices.push(
            serde_json::from_value(serde_json::json!({
                "id": "local", "name": "laptop", "platform": "linux",
                "capabilities": [
                    mast_proto::capabilities::SCHEDULED_TASK_WORK_ITEM_V1,
                    mast_proto::capabilities::SCHEDULED_TASK_OUTPUT_V1,
                ],
            }))
            .unwrap(),
        );
        state.local_device_id = Some("local".into());
        state
    });
    cx.new(|cx| crate::scheduled_tasks::ScheduledTasksPage::offline_table_fixture(state, cx))
}

/// Offline chat shell where the agent asks a question and the user has typed
/// a long answer of their own. The host takes side chats, so the panel offers
/// Clarify.
pub fn question_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(
        data_dir,
        |state, cx| {
            state.devices.push(
                serde_json::from_value(serde_json::json!({
                    "id": "local", "name": "This Mac", "platform": "macos",
                    "capabilities": [mast_proto::capabilities::SIDE_CHAT_V1],
                }))
                .unwrap(),
            );
            state.receive_transcript_frame(mast_doc::TranscriptFrame::Reset { reset: serde_json::from_value(serde_json::json!([
                {"id":"user","role":"user","parts":[{"id":"text","kind":"text","text":"Review the sidebar spacing."}],"createdAt":1788900000000_i64,"deviceId":"local"},
                {"id":"assistant","role":"assistant","parts":[{"id":"text","kind":"text","text":"The caption gap and the control gap disagree. I can fix it either way."},{"id":"ask","kind":"input","requestId":"req-1","questions":[{"id":"q1","header":"Approve command","question":"Allow this command? cargo test -p mast-ui --lib -- --test-threads=1","options":["Yes","No"],"allowCustom":true}]}],"createdAt":1788900001000_i64,"deviceId":"local","status":"streaming"}
            ])).unwrap() }, cx).unwrap();
        },
        cx,
    );
    shell.update(cx, |shell, cx| {
        shell.fixture_snapshot_type(
            "Use the control gap token for the captions, but only in the sidebar. The Overview \
             rows already read their gap from the same token, so changing it there would shift \
             every row. Keep the compact layout's smaller token as it is, and check the \
             walkthrough screens afterwards, since they reuse the sidebar captions. If the \
             caption row still looks cramped at the narrowest width, add one pixel of top \
             padding rather than a new token, and leave a note in the design doc so the next \
             change to the spacing scale accounts for it.\n\nOne more thing: the guided \
             layout draws a border around each caption, so check that the extra pixel doesn't \
             double up with it, and run the preview in both themes before you hand it back.",
            cx,
        )
    });
    shell
}

/// Settings → General: the Mast Manager row. `MAST_PREVIEW_MAST_MANAGER`
/// picks the state: `on` (default, a holder), `off`, `none` (on, no chat) or
/// `change` (a holder with "Change chat…" open).
pub fn general_settings_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    let variant = std::env::var("MAST_PREVIEW_MAST_MANAGER").unwrap_or_else(|_| "on".into());
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.local_device_id = Some("local".into());
        state.spaces = vec![serde_json::from_value(serde_json::json!({
            "id": "space-1", "deviceId": "local", "path": "/work/harbor",
            "name": "Harbor", "createdAt": "2026-01-01T00:00:00Z"
        }))
        .expect("space fixture")];
        for (id, title, minutes) in [("chat-api", "API coordinator", 9), ("chat-docs", "Docs sweep", 30)] {
            let at = chrono::Utc::now() - chrono::Duration::minutes(minutes);
            state.chats.push(serde_json::from_value(serde_json::json!({
                "id": id, "deviceId": "local", "title": title, "spaceId": "space-1",
                "archived": false, "createdAt": "2026-09-08T00:00:00Z",
                "lastMessageAt": at.to_rfc3339(),
            })).expect("chat fixture"));
        }
        let held = if variant == "change" { "on" } else { variant.as_str() };
        preview_mast_manager(&mut state, held, "claude-code", "Claude Opus 5.5");
        state
    });
    let page = cx.new(|cx| crate::settings::general::GeneralPage::new(state, cx));
    if variant == "change" {
        page.update(cx, |page, cx| page.open_change_list(cx));
    }
    page
}

/// Workflow pack settings with an import preview and recent imports, no RPC.
pub fn workflow_pack_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    use crate::settings::workflow_pack::{
        Choice, ImportPreview, ImportReview, ReceiptRow, ReceiptSummary, WorkflowPackPage,
    };
    use mast_proto::work_outline_templates::TemplateNode;
    use mast_proto::workflow_pack::{WorkflowPackScopePreview, WorkflowPackTemplatePreview};
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        let space = serde_json::from_value(serde_json::json!({
            "id": "space-1", "deviceId": "device-1", "path": "/work/atlas",
            "name": "Atlas", "createdAt": "2026-01-01T00:00:00Z"
        }))
        .expect("space fixture");
        state.spaces = vec![space];
        state.selected_space = Some("space-1".into());
        state
    });
    let texts = |items: &[&str]| items.iter().map(|text| text.to_string()).collect::<Vec<_>>();
    let node = |title: &str| TemplateNode { title: title.into(), ..Default::default() };
    let mut review = ImportReview::new(ImportPreview {
        preview_id: "fixture".into(),
        scopes: vec![
            WorkflowPackScopePreview {
                item_path: vec![],
                work_item_id: None,
                missing_from: None,
                current: texts(&["Run the tests before committing", "Keep commits small"]),
                incoming: texts(&["Run the tests before committing", "Write a short summary", "Link the ticket"]),
            },
            WorkflowPackScopePreview {
                item_path: texts(&["Projects", "Reviews"]),
                work_item_id: None,
                missing_from: Some(1),
                current: vec![],
                incoming: texts(&["Review for correctness first"]),
            },
            WorkflowPackScopePreview {
                item_path: texts(&["Tasks"]),
                work_item_id: Some("item-1".into()),
                missing_from: None,
                current: texts(&["Prefer small tasks"]),
                incoming: texts(&["One task per branch"]),
            },
        ],
        templates: vec![
            WorkflowPackTemplatePreview { name: "Feature".into(), current: Some(node("Feature")), incoming: node("Feature v2") },
            WorkflowPackTemplatePreview { name: "Bug".into(), current: None, incoming: node("Bug") },
        ],
    });
    review.scope_choices[0] = Choice::Append;
    review.scope_choices[2] = Choice::Replace;
    let receipts = vec![
        ReceiptRow {
            id: "r1".into(),
            created_at: chrono::Utc::now().timestamp_millis() - 3 * 3_600_000,
            undone_at: None,
            summary: ReceiptSummary { items_created: 1, instructions_added: 3, instructions_archived: 1, templates_added: 1, templates_replaced: 0 },
        },
        ReceiptRow {
            id: "r2".into(),
            created_at: chrono::Utc::now().timestamp_millis() - 2 * 86_400_000,
            undone_at: Some(1),
            summary: ReceiptSummary { instructions_added: 2, ..Default::default() },
        },
    ];
    cx.new(|cx| WorkflowPackPage::fixture(state, review, receipts, cx))
}

/// Offline chat shell with a single in-memory worker.
pub fn team_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture(data_dir, cx);
    shell.update(cx, |shell, cx| shell.fixture_snapshot_team(cx));
    shell
}

/// Offline chat shell with a side chat open in the right pane, an absorbed
/// exchange in the main transcript, and the chat menu open.
pub fn side_chat_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(data_dir, crate::shell::fixture_side_chat_state, cx);
    shell.update(cx, |shell, cx| shell.fixture_snapshot_side_chat(cx));
    shell
}

/// The model selector popover on a Claude chat, from the chat fixture.
/// `MAST_PREVIEW_MODEL_SELECTOR` picks the case: unset is a chat that has
/// reported no window (Context Window reads "Default" in the row and chip, "Default (set by Claude)" in its choices),
/// `reported` a chat whose last turn reported a 1M window, `new-chat` the
/// new-chat canvas, and `window` the unset chat with the Context Window
/// choices open beside the popover. `window-250k` is the same with 250K chosen.
pub fn model_selector_fixture(data_dir: PathBuf, window: &mut Window, cx: &mut App) -> Entity<crate::shell::Shell> {
    let case = std::env::var("MAST_PREVIEW_MODEL_SELECTOR").unwrap_or_default();
    let shell = chat_fixture_with(
        data_dir,
        |state, cx| match case.as_str() {
            "reported" => {
                state.context_usage = Some(mast_proto::ContextUsage { tokens: Some(120_000), window: Some(1_000_000) });
            }
            "new-chat" => state.select_chat(None, cx),
            "window-250k" => {
                for chat in &mut state.chats {
                    if let Some(config) = chat.config.as_mut() {
                        config.model_options.insert("contextWindow".into(), "250k".into());
                    }
                }
            }
            _ => {}
        },
        cx,
    );
    shell.update(cx, |shell, cx| {
        shell.fixture_snapshot_model_selector(matches!(case.as_str(), "window" | "window-250k").then_some("contextWindow"), window, cx)
    });
    shell
}

/// The chat fixture with its work item open on the Item tab. In Compact the
/// Item tab is the main window and the chat docks below it (D-70).
pub fn chat_item_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(data_dir, |state, _| preview_chat_outline(state), cx);
    shell.update(cx, |shell, cx| shell.open_item_tab(cx));
    shell
}

pub fn tracker_expanded_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture(data_dir, cx);
    shell.update(cx, |shell, cx| shell.fixture_snapshot_tracker_expanded(cx));
    shell
}

impl gpui::Render for OutlineFixture {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{div, prelude::*, px};
        div()
            .size_full()
            .flex()
            .child(div().w(px(420.)).h_full().child(self.outline.clone()))
            .child(div().flex_1().min_w_0().h_full().child(self.details.clone()))
    }
}

/// Construct the existing Work Outline fixture with an item details panel.
fn outline_with_requests(space: &str) -> mast_proto::WorkOutlineSnapshot {
    use crate::work_outline::store::{fixture_ids, fixture_snapshot};
    use mast_proto::{UserActionRequestState, UserActionRequestView};

    let mut snapshot = fixture_snapshot(space);
    snapshot.external_references.clear();
    // `MAST_PREVIEW_ITEM_PRS=1`: the item carries PR #7, and its chat links #8
    // (option D shows both once, in the Item tab).
    if std::env::var_os("MAST_PREVIEW_ITEM_PRS").is_some() {
        snapshot.external_references.push(crate::github::fixture::reference("pr7", space, fixture_ids::API, "app", 7));
    }
    let item = snapshot
        .items
        .iter_mut()
        .find(|item| item.id == fixture_ids::API)
        .unwrap();
    item.chat_ids.push("fixture-chat".into());
    if std::env::var_os("MAST_PREVIEW_ITEM_MANAGER").is_some() {
        // A project whose Manager has handed off once and never set any
        // Manager setting; its Settings tab shows them (`MAST_PREVIEW_SETTINGS_TAB`).
        // `chain` gives it a two-entry fallback chain.
        item.is_project = true;
        let fallback_chain = if std::env::var("MAST_PREVIEW_ITEM_MANAGER").is_ok_and(|value| value == "chain") {
            vec![
                mast_proto::StandingRoleModel { harness: "codex".into(), model: None },
                mast_proto::StandingRoleModel { harness: "claude-code".into(), model: Some("claude-sonnet-5-5".into()) },
            ]
        } else {
            Vec::new()
        };
        snapshot.standing_roles.push(mast_proto::StandingRole {
            id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, fixture_ids::API),
            role: mast_proto::StandingRoleKind::Manager,
            scope_item_id: fixture_ids::API.into(),
            current_chat_id: Some("fixture-chat".into()),
            chain: vec!["fixture-design".into(), "fixture-chat".into()],
            fallback_chain,
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        });
    }
    if std::env::var_os("MAST_PREVIEW_ROLE_STRIPES").is_some() {
        // D-68 stripes: a Manager on the API project, a Lead on API › Auth, a
        // Coordinator on UI, and Worker stripes (the Worker colour is on) on
        // item chats.
        if let Some(api) = snapshot.items.iter_mut().find(|item| item.id == fixture_ids::API) {
            api.is_project = true;
        }
        if let Some(auth) = snapshot.items.iter_mut().find(|item| item.id == fixture_ids::API_AUTH) {
            auth.chat_ids.push("fixture-design".into());
        }
        for (role, scope, chat) in [
            (mast_proto::StandingRoleKind::Manager, fixture_ids::API, "fixture-chat"),
            (mast_proto::StandingRoleKind::Lead, fixture_ids::API_AUTH, "fixture-design"),
            (mast_proto::StandingRoleKind::Coordinator, fixture_ids::UI, fixture_ids::CHAT_UI),
        ] {
            snapshot.standing_roles.push(mast_proto::StandingRole {
                id: mast_proto::standing_role_id(role, scope),
                role,
                scope_item_id: scope.into(),
                current_chat_id: Some(chat.into()),
                chain: vec![chat.into()],
                fallback_chain: Vec::new(),
                state: mast_proto::StandingRoleState::Idle,
                worker_model: None,
                read_only: None,
                disabled_at_ms: None,
            });
        }
    }
    if std::env::var_os("MAST_PREVIEW_INSTRUCTION_PROPOSALS").is_some() {
        snapshot.instruction_proposals.push(
            serde_json::from_value(serde_json::json!({
                "id": "preview-space-instruction",
                "spaceId": space,
                "target": {"scope": "spaceRoot"},
                "text": "Run release builds on the Fedora desktop.",
                "sourceRef": {"chatId": "fixture-chat"},
                "status": "pending"
            }))
            .expect("instruction proposal fixture"),
        );
    }
    // The queue preview leaves the requests out so its section fits the cell.
    let option_card = std::env::var_os("MAST_PREVIEW_REQUEST_OPTIONS").is_some();
    let requests: &[(&str, &str)] = if option_card || std::env::var_os("MAST_PREVIEW_QUEUE").is_some() {
        &[]
    } else {
        &[
            ("preview-approve", "Approve the proposed layout"),
            ("preview-review", "Review the implementation"),
        ]
    };
    for &(id, text) in requests {
        snapshot.user_action_requests.push(UserActionRequestView {
            id: id.into(),
            space_id: space.into(),
            work_item_id: fixture_ids::API.into(),
            chat_id: "fixture-chat".into(),
            text: text.into(),
            state: UserActionRequestState::Open,
            options: Vec::new(),
            kind: None,
            priority: None,
            origin_kind: Default::default(),
            message_id: None,
            tool_call_id: None,
            info: None,
            links: Vec::new(),
            facts: Vec::new(),
            dedupe_key: None,
            created_by: None,
            created_at: 1_760_000_000_000,
            resolution: None,
            deduped: false,
            origin_chat_available: true,
        });
    }
    if option_card {
        use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind, UserActionPriority};
        snapshot.user_action_requests.push(UserActionRequestView {
            id: "preview-options".into(),
            space_id: space.into(),
            work_item_id: fixture_ids::API.into(),
            chat_id: "fixture-chat".into(),
            text: "Approval ledger: confirm retention, UI placement and auto-capture-off behavior".into(),
            state: UserActionRequestState::Open,
            options: vec![
                RequestOption { id: "approve-defaults".into(), label: "Approve defaults".into(), detail: Some("180 days / 5,000 rows per Space; History inside the Approvals view; ledger records with auto-capture off.".into()), recommended: true },
                RequestOption { id: "change".into(), label: "Change one or more".into(), detail: Some("Reply with the retention period, placement or auto-capture rule you want.".into()), recommended: false },
            ],
            kind: Some(UserActionKind::Choose),
            priority: Some(UserActionPriority::Blocking),
            origin_kind: Default::default(),
            message_id: None,
            tool_call_id: None,
            info: Some("Three choices before coding. Defaults below are my recommendations; replying \"approve defaults\" is enough.\n\n1. **Retention** (recommended: 180 days or 5,000 rows per Space, whichever bites first). Shorter loses audit value; longer grows the synced registry. Pruned rows are deleted on every device, **permanently**.\n2. **UI placement** (recommended: a History list inside the existing Space-root Approvals view). Alternative is a new Space-level tab: more surface, no extra data.\n3. **Auto-capture off** (recommended: the ledger still records, as it closes the gap where manual prompts vanish). Alternative follows the setting and keeps that gap.\n\nUntil answered I write no code; once answered I build in a Mac worktree and test on the Fedora desktop.".into()),
            links: Vec::new(),
            facts: Vec::new(),
            dedupe_key: None,
            created_by: None,
            created_at: 1_760_000_000_000,
            resolution: None,
            deduped: false,
            origin_chat_available: true,
        });
    }
    // `MAST_PREVIEW_APPROVAL_CARD=1` adds an approval-rule proposal card for a pinned script, with
    // synthetic content laid out like the engine's `proposal_detail`: the rule, the pin and its
    // limit, a sourced-file warning with a count, a cut preview and the agent's note.
    if std::env::var_os("MAST_PREVIEW_APPROVAL_CARD").is_some() {
        let rule = serde_json::json!({
            "label": "Release tests", "harness": "codex", "argvPrefix": ["scripts/run_release_tests.sh"],
            "commandRegex": r"^scripts/run_release_tests\.sh [0-9a-f]{40}$", "cwdScope": "/fixture/project",
            "repositoryExecutable": "scripts/run_release_tests.sh",
            "sha256": "9f2c1a7d4e5b8a063c7d1e2f4a5b6c8d9e0f1a2b3c4d5e6f708192a3b4c5d6e7",
        });
        let preview = [
            "#!/bin/sh", "set -eu", ". ./lib/env.sh", ". ./lib/cargo.sh", "", "slot=${1:?slot}", "root=$(git rev-parse --show-toplevel)",
            "cd \"$root\"", "", "cargo nextest run -p mast-engine --test engine", "cargo test -p mast-ui --lib -- --test-threads=1",
        ];
        let info = format!(
            "Review this proposed rule. Accept rule enables it; agents cannot enable rules.\n\n{}\n\n\
             Pinned contents: sha256 9f2c1a7d4e5b8a063c7d1e2f4a5b6c8d9e0f1a2b3c4d5e6f708192a3b4c5d6e7, 8364 bytes. Accepting fails if the file changes first.\n\n\
             Only this script file is pinned. Anything it sources, runs or reads can change after you accept. The scan for sourced files below is a best-effort check and can miss some.\n\n\
             WARNING: this script sources ./lib/env.sh, ./lib/cargo.sh, ./lib/slots.sh, ./lib/log.sh, ./lib/git.sh, ./lib/paths.sh, ./lib/retry.sh, $HOME/.mast-env, and 3 more.\n\n\
             Showing the first {} of 214 lines. The rest is pinned but not shown here; read the whole file (repositoryExecutable under cwdScope) before accepting.\n\n{}\n\n\n\
             Agent's note: Runs the release tests for one commit in a Fedora slot, so each run no longer needs its own approval.",
            serde_json::to_string_pretty(&rule).unwrap_or_default(),
            preview.len(),
            preview.join("\n"),
        );
        snapshot.user_action_requests.push(UserActionRequestView {
            id: "preview-approval-card".into(),
            space_id: space.into(),
            work_item_id: fixture_ids::API.into(),
            chat_id: "fixture-chat".into(),
            text: format!("{}Release tests", mast_proto::APPROVAL_RULE_PROPOSAL_TEXT_PREFIX),
            state: UserActionRequestState::Open,
            options: Vec::new(),
            kind: Some(mast_proto::UserActionKind::Approve),
            priority: None,
            origin_kind: Default::default(),
            message_id: None,
            tool_call_id: None,
            info: Some(info),
            links: Vec::new(),
            facts: Vec::new(),
            dedupe_key: Some(format!("{}fixture-preview", mast_proto::APPROVAL_RULE_PROPOSAL_DEDUPE_PREFIX)),
            created_by: Some(mast_proto::WorkOutlineActor {
                kind: mast_proto::WorkOutlineActorKind::Agent,
                device_id: "fixture-device".into(),
                chat_id: Some("fixture-chat".into()),
                message_id: None,
            }),
            created_at: 1_760_000_100_000,
            resolution: None,
            deduped: false,
            origin_chat_available: true,
        });
    }
    if std::env::var_os("MAST_PREVIEW_QUEUE").is_some() {
        // "Launch v2" is a project whose queue holds API (running), UI
        // (ready) and the completed "Auth endpoints".
        for (id, key) in [(fixture_ids::API, "a0"), (fixture_ids::UI, "a1"), (fixture_ids::API_AUTH, "a2")] {
            if let Some(item) = snapshot.items.iter_mut().find(|item| item.id == id) {
                item.queue_order_key = Some(key.into());
            }
        }
        if let Some(project) = snapshot.items.iter_mut().find(|item| item.id == fixture_ids::LAUNCH) {
            project.is_project = true;
        }
    }
    if std::env::var_os("MAST_PREVIEW_RESYNC").is_some()
        && let Some(project) = snapshot.items.iter_mut().find(|item| item.id == fixture_ids::LAUNCH) {
        project.is_project = true;
    }
    snapshot
}

pub fn preview_chat_outline(state: &mut crate::state::AppState) {
    state.set_work_outline_for_test(outline_with_requests("fixture-space"));
}

pub fn outline_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Plain, cx)
}

/// Which variant of the Work Item Details preview to draw.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailsPreview {
    Plain,
    Swarm,
    /// A project with the Living docs ledger open (R23).
    LivingDocs,
    /// A project's Manager section with Hand Off asking for confirmation.
    Tracker,
    /// A project with the Queue, Manager and Models sections open.
    Project,
    Coordination,
    /// The Space root with only Models open, all seven roles.
    ModelsSpace,
    /// A project with only Models open and the Worker editor open.
    ModelsEditor,
    /// The Space root with only Models open and the Worker editor open.
    ModelsSpaceEditor,
    /// A project with every section closed, so only the summary chips show.
    Collapsed,
    /// A project with the Directives section open.
    Directives,
}

impl DetailsPreview {
    /// The previews that show the project the Manager preview is built on.
    fn on_project(self) -> bool {
        matches!(self, Self::Tracker | Self::Project | Self::Coordination | Self::ModelsEditor | Self::Collapsed | Self::Directives)
    }

    /// The previews of the Models section, whose host must accept model defaults.
    fn models(self) -> bool {
        matches!(self, Self::Project | Self::ModelsSpace | Self::ModelsEditor | Self::ModelsSpaceEditor | Self::Collapsed)
    }

    /// Which sections open: the page kind and the section ids, every other one closed.
    fn open_sections(self) -> Option<(crate::work_outline::section_state::DetailKind, &'static [&'static str])> {
        use crate::work_outline::section_state::DetailKind::{Project, SpaceRoot};
        let open: &'static [&'static str] = match self {
            Self::Project => &["queue", "manager", "models"],
            Self::Coordination => &["project"],
            Self::ModelsSpace | Self::ModelsEditor | Self::ModelsSpaceEditor => &["models"],
            Self::Collapsed => &[],
            Self::Directives => &["directives"],
            Self::Swarm => &["swarm"],
            Self::Plain | Self::LivingDocs | Self::Tracker => return None,
        };
        Some((if matches!(self, Self::ModelsSpace | Self::ModelsSpaceEditor) { SpaceRoot } else { Project }, open))
    }

    fn scene(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Swarm => "swarm",
            Self::LivingDocs => "living-docs",
            Self::Tracker => "tracker",
            Self::Project => "project",
            Self::Coordination => "coordination",
            Self::ModelsSpace => "models-space",
            Self::ModelsEditor => "models-editor",
            Self::ModelsSpaceEditor => "models-space-editor",
            Self::Collapsed => "collapsed",
            Self::Directives => "directives",
        }
    }
}

/// A project with the Manager chip, its Queue and per-role model defaults at the Space and the
/// project, with Queue, Manager and Models open.
pub fn project_details_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Project, cx)
}

pub fn project_coordination_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Coordination, cx)
}

/// The Space root with Models open: all seven roles and where each value comes from.
pub fn models_space_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::ModelsSpace, cx)
}

/// A project's Models section with the Worker model editor open on a loaded Claude Code catalog.
pub fn models_editor_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::ModelsEditor, cx)
}

/// The Space root's Models section with the Worker model editor open.
pub fn models_space_editor_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::ModelsSpaceEditor, cx)
}

/// A project with every section closed.
pub fn collapsed_details_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Collapsed, cx)
}

/// A Space and its device that accepts model defaults. Without them the Models section reads
/// "This Space's host cannot store model defaults yet" and its chips are not editable.
fn model_defaults_host(state: &mut crate::state::AppState, space: &str) {
    state.spaces = vec![serde_json::from_value(serde_json::json!({
        "id": space, "deviceId": "local", "path": "/fixture/project", "createdAt": "2026-09-08T00:00:00Z"
    })).unwrap()];
    state.devices = vec![serde_json::from_value(serde_json::json!({
        "id": "local", "name": "This Mac", "platform": "macos",
        "capabilities": [mast_proto::capabilities::ROLE_MODEL_DEFAULTS_V1]
    })).unwrap()];
}

/// Model defaults for the Models previews: the Space sets five roles, the project (when given)
/// sets the Worker model and the Reviewer effort, so every source badge but "This item" shows.
fn model_defaults_snapshot(mut snapshot: mast_proto::WorkOutlineSnapshot, project: Option<&str>) -> mast_proto::WorkOutlineSnapshot {
    use mast_proto::{FieldSetting, LaunchRole, ReasoningLevel, RoleModelSetting, StandingRoleModel};
    let model = |harness: &str, id: &str| {
        FieldSetting::Value(StandingRoleModel { harness: harness.into(), model: Some(id.into()) })
    };
    {
        let space = &mut snapshot.space_settings.role_model_defaults;
        space.set(LaunchRole::Worker, RoleModelSetting {
            model: model("claude-code", "claude-opus-5-5"),
            effort: FieldSetting::Value(ReasoningLevel::High),
            ..Default::default()
        });
        space.set(LaunchRole::Reviewer, RoleModelSetting {
            model: model("codex", "gpt-6.2-sol"),
            effort: FieldSetting::Value(ReasoningLevel::High),
            ..Default::default()
        });
        space.set(LaunchRole::Verifier, RoleModelSetting {
            effort: FieldSetting::Value(ReasoningLevel::Low),
            ..Default::default()
        });
        space.set(LaunchRole::Lead, RoleModelSetting { model: model("claude-code", "claude-fable-5-1"), ..Default::default() });
        space.set(LaunchRole::Assistant, RoleModelSetting {
            model: model("claude-code", "claude-sonnet-5"),
            effort: FieldSetting::Value(ReasoningLevel::Medium),
            ..Default::default()
        });
    }
    if let Some(item) = project.and_then(|id| snapshot.items.iter_mut().find(|item| item.id == id)) {
        item.model_defaults.set(LaunchRole::Worker, RoleModelSetting {
            model: model("claude-code", "claude-sonnet-5"),
            ..Default::default()
        });
        item.model_defaults.set(LaunchRole::Reviewer, RoleModelSetting {
            effort: FieldSetting::Value(ReasoningLevel::Low),
            ..Default::default()
        });
    }
    snapshot
}

/// The Manager preview's project, queued and with model defaults.
fn project_details_snapshot(space: &str) -> mast_proto::WorkOutlineSnapshot {
    use crate::work_outline::store::fixture_ids;
    let mut snapshot = crate::work_outline::details_panel::manager_preview_snapshot(outline_with_requests(space));
    for (id, key) in [(fixture_ids::API, "a0"), (fixture_ids::UI, "a1"), (fixture_ids::API_AUTH, "a2")] {
        if let Some(item) = snapshot.items.iter_mut().find(|item| item.id == id) {
            item.queue_order_key = Some(key.into());
        }
    }
    model_defaults_snapshot(snapshot, Some(fixture_ids::LAUNCH))
}

/// Write which sections are open so the panel loads them as the user's own choice: it reads
/// `overview-details-sections.json` from the state's data directory, and nothing in the details
/// module is reachable from here to collapse them.
fn preseed_detail_sections(dir: &std::path::Path, kind: crate::work_outline::section_state::DetailKind, open: &[&str]) {
    use crate::work_outline::section_state::{apply_choice, registry};
    let mut set = std::collections::BTreeSet::new();
    for spec in registry(kind) {
        apply_choice(&mut set, kind, spec.id, open.contains(&spec.id));
    }
    if let Err(error) = crate::overview_positions::save_string_set_unique(dir, crate::overview_positions::DETAILS_SECTIONS_FILE, &set) {
        tracing::warn!(%error, "preseeding the details sections failed");
    }
}

/// The Tracker docked at its narrow width: the `tracker-expanded` fixture without the takeover.
/// The window is narrowed by the preview (see `ui_preview/render.rs`), which narrows the pane.
pub fn tracker_docked_narrow_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture(data_dir, cx);
    shell.update(cx, |shell, cx| shell.fixture_snapshot_team(cx));
    shell
}

/// Start Chat opened on an item whose Space has a Worker default: the picker is seeded from it and
/// the dialog names where it came from.
pub fn start_chat_prefill_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(
        data_dir,
        |state, _| {
            use mast_proto::{FieldSetting, LaunchRole, ReasoningLevel, RoleModelSetting, StandingRoleModel};
            let mut snapshot = outline_with_requests("fixture-space");
            snapshot.space_settings.role_model_defaults.set(LaunchRole::Worker, RoleModelSetting {
                model: FieldSetting::Value(StandingRoleModel { harness: "claude-code".into(), model: Some("claude-opus-5-5".into()) }),
                effort: FieldSetting::Value(ReasoningLevel::High),
                ..Default::default()
            });
            state.set_work_outline_for_test(snapshot);
        },
        cx,
    );
    shell.update(cx, |shell, cx| {
        let _ = shell.open_start_chat("fixture-space", crate::work_outline::store::fixture_ids::API, cx);
    });
    shell
}

/// Start Chat on an item whose Space resolves on this device: the target is the Space folder's
/// checkout, its worktrees are listed and validation passed, so "Where it runs" offers its radios.
pub fn start_chat_worktrees_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    let shell = chat_fixture_with(
        data_dir,
        |state, _| {
            let mut snapshot = outline_with_requests("fixture-space");
            snapshot.execution_space = Some(mast_proto::ExecutionSpace {
                space_id: "fixture-space".into(),
                path: "/work/mast".into(),
                device_id: String::new(),
            });
            state.set_work_outline_for_test(snapshot);
        },
        cx,
    );
    shell.update(cx, |shell, cx| {
        let _ = shell.open_start_chat("fixture-space", crate::work_outline::store::fixture_ids::API, cx);
        shell.preview_start_chat_ready(cx);
    });
    shell
}

/// The Work Outline fixture on a project whose Manager has handed off once,
/// with the Manager section expanded: holder, settings, Hand Off confirmation
/// and holder history.
pub fn manager_details_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Tracker, cx)
}

/// The Work Outline fixture with the project's Swarm section open: two Leads,
/// Living Docs freshness, provider quota and a REQ matrix.
pub fn swarm_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Swarm, cx)
}

/// The Work Outline fixture with the project's Living docs ledger open: one
/// row of each status, the owed row chosen, and the Register form.
pub fn living_docs_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::LivingDocs, cx)
}

fn outline_fixture_with(data_dir: PathBuf, preview: DetailsPreview, cx: &mut App) -> Entity<impl Render + use<>> {
    use crate::work_outline::{
        model::{OutlineChat, OutlineSpace},
        outline_view::{OutlineInputs, OutlineView},
        store::{WorkOutlineLoad, fixture_ids},
    };
    // The shell below would otherwise start the host's tray, which blocks on D-Bus.
    crate::status_light::NATIVE_CHROME_SUPPRESSED.store(true, std::sync::atomic::Ordering::Relaxed);
    let swarm = preview == DetailsPreview::Swarm;
    let living_docs = preview == DetailsPreview::LivingDocs;
    let tracker = preview == DetailsPreview::Tracker;
    // The Models previews carry their own snapshot (defaults at the Space and the project) in the
    // state, the outline and the panel, and open the sections they show from a preseeded file.
    let variant = match preview {
        DetailsPreview::Project | DetailsPreview::Coordination | DetailsPreview::ModelsEditor | DetailsPreview::Collapsed => Some(project_details_snapshot("s1")),
        DetailsPreview::Directives => Some(directives_details_snapshot("s1")),
        DetailsPreview::ModelsSpace => Some(model_defaults_snapshot(outline_with_requests("s1"), None)),
        DetailsPreview::ModelsSpaceEditor => {
            // No required actions, so the open editor sits inside the window.
            let mut snapshot = model_defaults_snapshot(outline_with_requests("s1"), None);
            snapshot.user_action_requests.clear();
            Some(snapshot)
        }
        DetailsPreview::Plain | DetailsPreview::Swarm | DetailsPreview::LivingDocs | DetailsPreview::Tracker => None,
    };
    let sections_dir = preview.open_sections().map(|(kind, open)| {
        let dir = data_dir.join(format!("details-sections-{}", preview.scene()));
        preseed_detail_sections(&dir, kind, open);
        dir
    });
    let chats = if preview == DetailsPreview::Swarm {
        crate::work_outline::details_panel::swarm_preview_chats()
    } else if preview.on_project() {
        crate::work_outline::details_panel::manager_preview_chats()
    } else if std::env::var_os("MAST_PREVIEW_REQUEST_OPTIONS").is_some() {
        vec![OutlineChat {
            id: "fixture-chat".into(),
            space_id: Some("s1".into()),
            parent_chat_id: None,
            title: "Approval ledger".into(),
            status: mast_proto::ChatIndicator::Idle,
            archived: false,
            stale: false,
            branch: None,
            harness: None,
            pr_number: None,
            visible: true,
            activity: 0,
            launch_role: None,
            tool_failures: None,
        }]
    } else if preview == DetailsPreview::Plain {
        item_page_preview_chats()
    } else {
        Vec::new()
    };
    let state = cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
        state.selected_space = Some("s1".into());
        if std::env::var_os("MAST_PREVIEW_APPROVAL_RULE").is_some()
            || std::env::var_os("MAST_PREVIEW_APPROVAL_LEDGER").is_some()
        {
            state.linear.accounts = Some(Vec::new());
        }
        state.set_work_outline_for_test(variant.clone().unwrap_or_else(|| outline_with_requests("s1")));
        if preview.models() {
            model_defaults_host(&mut state, "s1");
        }
        state.data_dir = sections_dir.clone();
        if std::env::var_os("MAST_PREVIEW_ARTIFACTS").is_some() {
            state.set_test_artifacts(artifact_list_fixture("s1", fixture_ids::API));
        }
        state
    });
    if preview == DetailsPreview::Directives {
        seed_directives_store(&state, "s1", fixture_ids::LAUNCH, cx);
    }
    let boot = crate::EngineBootConfig {
        data_dir,
        ipc_port: 0,
        edge_url: String::new(),
        edge_token: None,
        org_id: None,
        workos_client_id: None,
        default_harness: mast_proto::HarnessId::Mock,
    };
    let shell = cx.new(|cx| crate::shell::Shell::new(state.clone(), boot, cx));
    let outline = cx.new(|cx| OutlineView::new(state.clone(), cx));
    outline.update(cx, |outline, cx| {
        outline.set_inputs(
            OutlineInputs {
                spaces: vec![OutlineSpace {
                    id: "s1".into(),
                    label: "Project".into(),
                    load: WorkOutlineLoad::Ready(Arc::new(variant.clone().unwrap_or_else(|| outline_with_requests("s1")))),
                    hidden: false,
                }],
                chats: chats.clone(),
                ..Default::default()
            },
            cx,
        )
    });
    let details = cx.new(|cx| {
        crate::work_outline::details_panel::WorkItemDetails::new(
            state,
            shell.downgrade(),
            "s1".into(),
            // `MAST_PREVIEW_QUEUE=project` shows the project's own queue.
            if std::env::var_os("MAST_PREVIEW_APPROVAL_RULE").is_some()
                || std::env::var_os("MAST_PREVIEW_APPROVAL_LEDGER").is_some()
                || matches!(preview, DetailsPreview::ModelsSpace | DetailsPreview::ModelsSpaceEditor)
            {
                ""
            } else if swarm
                || living_docs
                || preview.on_project()
                || std::env::var("MAST_PREVIEW_QUEUE").as_deref() == Ok("project")
                || std::env::var_os("MAST_PREVIEW_RESYNC").is_some()
            {
                fixture_ids::LAUNCH
            } else {
                fixture_ids::API
            }
            .into(),
            cx,
        )
    });
    details.update(cx, |details, cx| {
        if swarm {
            details.set_preview_swarm(cx);
        }
        if living_docs {
            details.set_preview_living_docs(cx);
        }
        if tracker {
            details.set_preview_manager();
        }
        details.set_data(
            Some(Arc::new(if let Some(snapshot) = variant {
                snapshot
            } else if swarm || living_docs {
                crate::work_outline::details_panel::swarm_preview_snapshot(outline_with_requests("s1"))
            } else if tracker {
                crate::work_outline::details_panel::manager_preview_snapshot(outline_with_requests("s1"))
            } else if preview == DetailsPreview::Plain {
                item_page_preview_snapshot(outline_with_requests("s1"))
            } else {
                outline_with_requests("s1")
            })),
            Arc::new(chats),
        );
        // The plain item page draws as the Item tab (`panel_surface`), with its glance rail.
        details.panel_surface = preview == DetailsPreview::Plain;
        // `MAST_PREVIEW_ITEM_TAB=1` draws any details screen as the Item tab, on the pane fill.
        if std::env::var("MAST_PREVIEW_ITEM_TAB").as_deref() == Ok("1") {
            details.panel_surface = true;
        }
        if matches!(preview, DetailsPreview::ModelsEditor | DetailsPreview::ModelsSpaceEditor) {
            details.set_preview_models_editor(cx);
        }
        if preview == DetailsPreview::ModelsSpace {
            // 2026-11-30 12:00 UTC.
            details.set_preview_prices_synced(1_796_040_000_000, cx);
        }
        // `MAST_PREVIEW_RESYNC=1` shows a project with a re-sync awaiting review;
        // `MAST_PREVIEW_RESYNC=questions` one that needs the user's decision.
        if std::env::var("MAST_PREVIEW_RESYNC").as_deref() == Ok("questions") {
            details.set_preview_resync(serde_json::json!({
                "taskId": "task", "coverageComplete": true,
                "job": {
                    "status": "needsDecision",
                    "questions": [{
                        "key": "a1", "text": "Does the 2026-11-24 note on Cargo slots replace the plan's limit of one slot?",
                        "sources": ["Plan r7: one Cargo slot", "Mast development instruction, 2026-11-24: two slots"],
                    }],
                },
                "diff": [],
            }), cx);
        } else if std::env::var_os("MAST_PREVIEW_RESYNC").is_some() {
            details.set_preview_resync(serde_json::json!({
                "taskId": "task", "coverageComplete": true,
                "job": {
                    "status": "readyForReview", "proposalHash": "0f3a",
                    "summary": "Two Cargo slots and a 65 GiB floor replace one slot and 50 GB.",
                    "evidence": ["Mast development instruction, 2026-11-24: two slots, 65 GiB floor."],
                },
                "diff": [
                    {"kind": "same", "text": "## Builds"},
                    {"kind": "removed", "text": "Use one Cargo slot and keep 50 GB free."},
                    {"kind": "added", "text": "Use two Cargo slots and keep 65 GiB free."},
                    {"kind": "same", "text": "Touch the crate roots when switching worktrees."},
                ],
            }), cx);
        }
        // `MAST_PREVIEW_APPROVAL_LEDGER=1` opens the Space root's Approvals view with the per-request list.
        if std::env::var_os("MAST_PREVIEW_APPROVAL_LEDGER").is_some() {
            let command = "cargo nextest run -p mast-engine --test engine";
            let report = |id: &str, command: &str, answer: bool| -> mast_proto::FrictionReport {
                serde_json::from_value(serde_json::json!({
                    "id": id, "kind": "permission", "summary": "Approve command requested",
                    "whatHappened": format!("Codex wants to run `{command}`. Allow it? Reason: sandbox"),
                    "workaround": null, "suggestion": null,
                    "approval": {"command": command, "why": "sandbox", "answer": answer, "exact": true},
                    "provenance": {"chatId": "chat-1", "harness": "codex", "model": null, "spaceId": "s1", "createdAt": 1, "source": "auto"},
                    "fingerprint": id, "occurrences": 3, "lastSeen": 1, "status": "open"
                })).unwrap()
            };
            let now = crate::artifacts::model::now_ms();
            let entry = |id: &str, command: &str, decision: &str, decider: &str, ago: i64, rule: Option<&str>| -> mast_proto::ApprovalLedgerEntry {
                serde_json::from_value(serde_json::json!({
                    "id": id, "spaceId": "s1", "chatId": "chat-1", "requestId": format!("req-{id}"),
                    "workItemId": fixture_ids::API, "harness": "codex", "command": command, "source": "prompt",
                    "requestedAt": now - ago, "decision": decision, "decider": decider, "ruleId": rule
                })).unwrap()
            };
            let entries = vec![
                entry("a", command, "allowed", "space_rule", 4 * 60_000, Some("rule-1")),
                entry("b", command, "cancelled", "teardown", 55 * 60_000, None),
                entry("c", "pgrep -f cargo", "denied", "user", 3 * 3_600_000, None),
                entry("d", command, "allowed", "user", 26 * 3_600_000, None),
            ];
            details.set_preview_approval_ledger(
                vec![report("nextest", command, true), report("pgrep", "pgrep -f cargo", false)],
                mast_proto::ListApprovalLedgerResult { total: entries.len(), entries },
                cx,
            );
        }
        if std::env::var_os("MAST_PREVIEW_APPROVAL_RULE").is_some() {
            let mut rule = mast_proto::work_outline::suggested_approval_rules("s1")[0].clone();
            rule.label = "Release tests".into();
            rule.argv_prefix = vec!["scripts/run_release_tests.sh".into()];
            rule.command_regex = Some(r"^scripts/run_release_tests\.sh [0-9a-f]{40}$".into());
            rule.cwd_scope = Some("/fixture/project".into());
            rule.require_isolated_home = false;
            rule.constraints = Some(mast_proto::work_outline::ApprovalRuleConstraints {
                environment: Some(vec!["CARGO_INCREMENTAL=0".into(), "PYTHONDONTWRITEBYTECODE=1".into()]),
                repository_executable: Some(mast_proto::work_outline::RepositoryApprovalExecutable { path: "scripts/run_release_tests.sh".into(), sha256: None }),
            });
            details.edit_approval_rule(rule, cx);
        }
    });
    cx.new(|_| OutlineFixture {
        outline,
        details,
        _shell: shell,
    })
}

/// The item's artifact list: a pinned plan, two scheduled tasks' results and
/// an ordinary artifact that is newer than both. Shown by the `details` screen
/// with `MAST_PREVIEW_ARTIFACTS=1`; expected order is plan, both results
/// (newest first), then the newer ordinary artifact.
fn artifact_list_fixture(space: &str, item: &str) -> mast_proto::ArtifactsSnapshot {
    let now = crate::artifacts::model::now_ms();
    let (minute, hour) = (60_000, 3_600_000);
    let artifact = |id: &str, title: &str, role: String, age: i64, plan: bool| {
        mast_proto::ArtifactView {
            id: id.into(),
            space_id: space.into(),
            device_id: "local".into(),
            work_item_id: Some(item.into()),
            title: title.into(),
            kind: mast_proto::ArtifactKind::Markdown,
            role: Some(role),
            folder: "api".into(),
            stored_path: format!("/repo/.mast/artifacts/api/{id}.md"),
            current_revision: 3,
            created_at: now - 48 * hour,
            updated_at: now - age,
            pinned_as_plan: plan,
            ..Default::default()
        }
    };
    mast_proto::ArtifactsSnapshot {
        space_id: space.into(),
        artifacts: vec![
            artifact("scratch", "Scratch notes", "doc".into(), 5 * minute, false),
            artifact(
                "slack",
                "Results: Slack digest",
                mast_proto::ScheduledRunResults::role_for("slack"),
                2 * hour,
                false,
            ),
            artifact("plan", "Delivery plan", "plan".into(), 30 * hour, true),
            artifact(
                "github",
                "Results: GitHub review queue",
                mast_proto::ScheduledRunResults::role_for("github"),
                5 * hour,
                false,
            ),
        ],
        ..Default::default()
    }
}

/// Offline token usage page. No engine or user store is opened.
pub fn token_usage_fixture(tab:usize,cx:&mut App)->Entity<impl Render + use<>> {
    let state=cx.new(|_|crate::state::AppState::new());
    cx.new(|cx|crate::settings::token_usage::TokenUsagePage::fixture(state,tab,cx))
}

/// Construct a transcript diagram card with a deterministic preview.
pub fn diagram_card_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    crate::artifacts::preview_thumb::snapshot_fixture(cx)
}

/// Worker, Lead, Manager, Coordinator and Pinned rows side by side with the
/// Worker colour on, each wearing the Overview rail's role stripe, so close
/// role hues can be compared at stripe size.
pub fn role_stripes_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    cx.new(|_| RoleStripes)
}

struct RoleStripes;

impl Render for RoleStripes {
    fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{SharedString, div, prelude::*, px};
        use mast_theme::RoleColorKey::*;
        let theme = Theme::of(cx).clone().with_worker_colour(true);
        let rows = [Worker, Lead, ProjectManager, Coordinator, Pinned].map(|key| {
            let color = theme.role_strip(key);
            let rgb = gpui::Rgba::from(color);
            let byte = |c: f32| (c * 255.0).round() as u8;
            let hex = format!("#{:02x}{:02x}{:02x}", byte(rgb.r), byte(rgb.g), byte(rgb.b));
            div()
                .id(SharedString::from(format!("role-stripe-{key:?}")))
                .relative()
                .w(px(280.0))
                .pl(px(14.0))
                .py(px(6.0))
                .bg(theme.surface)
                .child(crate::components::outline_role_stripe(format!("role-stripe-rail-{key:?}"), 14.0, color, &theme))
                .child(format!("{} · {hex}", key.label()))
        });
        div().size_full().p(px(24.0)).flex().flex_col().gap(px(2.0)).bg(theme.bg).text_color(theme.text).children(rows)
    }
}

// ---------------------------------------------------------------------------------------------
// Directives: the review card, the diff view, the item section and the hand-off dialog block
// ---------------------------------------------------------------------------------------------

/// The instant every directive preview treats as now, so countdowns read the same on every run.
const DIRECTIVES_NOW: i64 = 1_796_000_000_000;

/// The engine's review card of the mockup's project: counts and the earliest auto-confirm instant.
fn directive_card_request(space: &str) -> mast_proto::UserActionRequestView {
    use mast_proto::work_outline_user_actions::{RequestFact, UserActionKind, UserActionPriority};
    use crate::work_outline::store::fixture_ids::LAUNCH;
    let fact = |label: &str, value: &str| RequestFact { label: label.into(), value: value.into() };
    mast_proto::UserActionRequestView {
        id: "directive-card".into(),
        space_id: space.into(),
        work_item_id: LAUNCH.into(),
        chat_id: String::new(),
        text: "Hand-off contents: Mast v0.3.0 release build".into(),
        state: mast_proto::UserActionRequestState::Open,
        options: Vec::new(),
        kind: Some(UserActionKind::Review),
        priority: Some(UserActionPriority::Fyi),
        origin_kind: mast_proto::UserActionOriginKind::System,
        message_id: None,
        tool_call_id: None,
        info: None,
        links: Vec::new(),
        facts: vec![
            fact("New", "2"),
            fact("Dropped", "2"),
            fact("Changed", "1"),
            fact("Agent proposals", "1"),
            fact("Auto-confirms at", &(DIRECTIVES_NOW + 23 * 3_600_000).to_string()),
        ],
        dedupe_key: Some(format!("directives:{LAUNCH}")),
        created_by: None,
        created_at: DIRECTIVES_NOW - 40 * 60_000,
        resolution: None,
        deduped: false,
        origin_chat_available: false,
    }
}

/// The Manager preview's project renamed to the mockup's, with the review card open.
fn directives_snapshot(space: &str) -> mast_proto::WorkOutlineSnapshot {
    let mut snapshot = crate::work_outline::details_panel::manager_preview_snapshot(outline_with_requests(space));
    directives_project(&mut snapshot, space);
    snapshot
}

/// The Project details preview's snapshot with the review card open.
fn directives_details_snapshot(space: &str) -> mast_proto::WorkOutlineSnapshot {
    let mut snapshot = project_details_snapshot(space);
    directives_project(&mut snapshot, space);
    snapshot
}

fn directives_project(snapshot: &mut mast_proto::WorkOutlineSnapshot, space: &str) {
    if let Some(project) = snapshot.items.iter_mut().find(|item| item.id == crate::work_outline::store::fixture_ids::LAUNCH) {
        project.title = "Mast v0.3.0 release build".into();
    }
    snapshot.user_action_requests.push(directive_card_request(space));
}

/// A state with this Mac as the device: it can retire copies, so a pending copy reads
/// "pending on This Mac" instead of "peer cannot retire".
fn directives_state(snapshot: mast_proto::WorkOutlineSnapshot, data_dir: Option<PathBuf>, cx: &mut App) -> Entity<crate::state::AppState> {
    cx.new(|_| {
        let mut state = crate::state::AppState::new();
        state.connection = mast_proto::view::ConnectionStatus::Ready;
        state.workspace_scope = Some(mast_proto::WorkspaceScope::Local);
        state.selected_space = Some("s1".into());
        state.local_device_id = Some("local".into());
        state.devices = vec![serde_json::from_value(serde_json::json!({
            "id": "local", "name": "This Mac", "platform": "macos",
            "capabilities": [
                mast_proto::capabilities::DIRECTIVE_LEDGER_V1,
                mast_proto::capabilities::DIRECTIVE_RETIRE_V1,
            ]
        })).unwrap()];
        state.set_work_outline_for_test(snapshot);
        state.data_dir = data_dir;
        state
    })
}

/// Fill the shared directives store of `(space, project)` with the mockup's rows: D-21 confirms
/// on the clock, D-22 is an agent proposal, D-7 is replaced by D-3, D-12 expired and D-5 changed,
/// with fourteen rows carried since generation 7.
fn seed_directives_store(state: &Entity<crate::state::AppState>, space: &str, project: &str, cx: &mut App) {
    seed_directives_store_with(state, space, project, false, cx);
}

/// [`seed_directives_store`], with `long_text` giving the active rows D-21 and D-5 paragraph-long text.
fn seed_directives_store_with(state: &Entity<crate::state::AppState>, space: &str, project: &str, long_text: bool, cx: &mut App) {
    use mast_proto::directives::{ApprovedBase, ConflictPair, DirectiveDiff, DirectiveSetReply, DirectiveView};
    use serde_json::json;
    let (min, hour) = (60_000_i64, 3_600_000_i64);
    let row = |id: &str, label: &str, kind: &str, topic: &str, text: &str, status: serde_json::Value, age: i64, extra: serde_json::Value| -> DirectiveView {
        let mut value = json!({
            "id": id, "label": label, "spaceId": space, "projectItemId": project,
            "scope": {"scope": "workItem", "workItemId": project},
            "kind": kind, "topic": topic, "text": text, "status": status,
            "createdAt": DIRECTIVES_NOW - age, "updatedAt": DIRECTIVES_NOW - age,
        });
        if let Some(extra) = extra.as_object() {
            for (key, entry) in extra {
                value[key.as_str()] = entry.clone();
            }
        }
        serde_json::from_value(value).expect("directive fixture")
    };
    let long = "Never ship a change to the approved directive set without recording who asked for it and why. ".repeat(4);
    let active = json!({"state": "active"});
    let approved = json!({"review": {"at": 1}, "source": {"kind": "user"}});
    let message = |id: &str, excerpt: &str| json!({"source": {"kind": "userMessage", "chatId": "chat-1", "messageId": id, "excerpt": excerpt}});
    let copy = |id: &str, directive: &str, kind: &str, locator: &str, state: &str| json!({
        "id": id, "directiveId": directive, "kind": kind, "locator": locator, "deviceId": "local",
        "state": {"kind": state, "deviceId": "local"}, "recordedAt": 1,
    });
    let background = [
        ("d1", "D-1", "rule", "commits.sign", "Sign every commit with the release key."),
        ("d2", "D-2", "rule", "gate.full", "Run the full gate before asking for review."),
        ("d4", "D-4", "preference", "models.worker", "Implementation workers use Sonnet 5.5."),
        ("d6", "D-6", "rule", "repo.public", "Public repositories carry no personal paths."),
        ("d8", "D-8", "decision", "ui.density", "Tables stay at 4 rows with Show all."),
        ("d9", "D-9", "decision", "item.layout", "Item page layout: option A."),
        ("d10", "D-10", "rule", "tests.serial", "UI tests run serially."),
        ("d11", "D-11", "rule", "docs.changelog", "Every change adds a changelog bullet."),
        ("d13", "D-13", "preference", "time.zone", "Times read in Eastern."),
        ("d14", "D-14", "preference", "models.haiku", "Haiku tier uses claude-haiku-5-5, never 4.5."),
        ("d15", "D-15", "rule", "git.merge", "Nobody merges without the reviewer's line."),
        ("d16", "D-16", "rule", "cargo.cache", "All builds share one Cargo target directory."),
        ("d17", "D-17", "decision", "release.channel", "Releases ship on the stable channel."),
        ("d18", "D-18", "preference", "chat.titles", "Chat titles stay short."),
    ];
    let mut views: Vec<DirectiveView> = vec![
        row("d21", "D-21", "preference", "handoff.addenda", if long_text { &long } else { "New MacBook instructions go in addendum files in ~/Work/stash, never as edits to MACBOOK-TAKEOVER.md." }, active.clone(), 40 * min,
            json!({"provisional": true, "source": {"kind": "userMessage", "chatId": "chat-1", "messageId": "m-21", "excerpt": "addenda go in stash"}})),
        row("d5", "D-5", "rule", "commits.attribution", if long_text { &long } else { "Commits carry no agent attribution. Naming providers as features is fine." }, active.clone(), 95 * min,
            {
                let mut extra = message("m-5", "no attribution");
                extra["provisional"] = json!(true);
                extra["copies"] = json!([copy("cp6", "d5", "repoDoc", "scripts/strip-attrib.sh", "owed")]);
                extra
            }),
        row("d22", "D-22", "rule", "cargo.uiflow", "Run ui-flow scenarios one at a time on an owned slot.", json!({"state": "proposed"}), 95 * min,
            json!({"source": {"kind": "agent", "chatId": "fixture-design"}})),
        row("d3", "D-3", "rule", "cargo.slots", "Desktop slots a\u{2013}f; heavy cap 2 in a\u{2013}d, 1 in e/f.", active.clone(), 20 * hour, approved.clone()),
    ];
    for (id, label, kind, topic, text) in background {
        views.push(row(id, label, kind, topic, text, active.clone(), 90 * hour, approved.clone()));
    }
    let mut old = approved.clone();
    old["copies"] = json!([
        copy("cp1", "d7", "instruction", "Space-root instruction", "pending"),
        copy("cp2", "d7", "claudeMemory", "desktop-build-capacity.md", "pending"),
        copy("cp3", "d7", "repoDoc", "/fixture/project/project-memory.md", "owed"),
    ]);
    views.push(row("d7", "D-7", "rule", "cargo.slots", "One job per slot a/b/c, cap 3 total.", json!({"state": "superseded", "by": ["d3"], "at": DIRECTIVES_NOW - 30 * min}), 100 * hour, old));
    let mut expired = approved.clone();
    expired["copies"] = json!([
        copy("cp4", "d12", "claudeMemory", "haiku-5-5-not-4-5.md", "retired"),
        copy("cp5", "d12", "repoDoc", "/fixture/project/coord4.md", "owed"),
    ]);
    views.push(row("d12", "D-12", "rule", "models.haiku", "Flag CHEAPEST_CLAUDE_MODEL (still Haiku 4.5) to the coordinator.", json!({"state": "expired", "reason": "item e441132a completed"}), 100 * hour, expired));
    views.push(row("d19", "D-19", "rule", "gate.old", "Run the gate twice.", json!({"state": "superseded", "by": ["d2"], "at": 1}), 200 * hour, approved.clone()));
    views.push(row("d20", "D-20", "rule", "tmp.cleanup", "Clean the scratch directory weekly.", json!({"state": "expired", "reason": "expiry time reached"}), 200 * hour, approved.clone()));
    views.push(row("d23", "D-23", "preference", "ui.theme", "Use the dark theme in previews.", json!({"state": "rejected"}), 200 * hour, json!({"rejection": {"at": 1}, "source": {"kind": "agent", "chatId": "fixture-design"}})));

    let carried: Vec<String> = std::iter::once("d3".to_owned())
        .chain(["d1", "d2", "d4", "d6", "d8", "d9", "d10", "d11", "d13", "d14", "d15", "d16", "d17"].into_iter().map(str::to_owned))
        .collect();
    let diff: DirectiveDiff = serde_json::from_value(json!({
        "baseRevisionId": "d-rev-11",
        "added": ["d21", "d22"],
        "dropped": [
            {"id": "d7", "label": "D-7", "text": "One job per slot a/b/c, cap 3 total.", "status": {"state": "superseded", "by": ["d3"], "at": 1}},
            {"id": "d12", "label": "D-12", "text": "Flag CHEAPEST_CLAUDE_MODEL (still Haiku 4.5) to the coordinator.", "status": {"state": "expired", "reason": "item e441132a completed"}},
        ],
        "changed": [{"id": "d5", "label": "D-5", "oldText": "No agent or provider names.", "newText": "Commits carry no agent attribution. Naming providers as features is fine."}],
        "carried": carried,
    })).expect("directive diff fixture");
    let pair: ConflictPair = serde_json::from_value(json!({
        "left": {"label": "instruction", "text": "Heavy jobs use one slot at a time.", "locator": "Mast development instruction"},
        "right": {"directiveId": "d3", "label": "D-3", "text": "Desktop slots a\u{2013}f; heavy cap 2 in a\u{2013}d, 1 in e/f."},
    })).expect("conflict fixture");
    let base = ApprovedBase { revision_id: "d-rev-11".into(), generation: 7, approved_at: DIRECTIVES_NOW - 40 * hour };
    let set: DirectiveSetReply = serde_json::from_value(json!({
        "revision": {"id": "d-rev-14", "generation": 9, "hash": "h14", "createdAt": DIRECTIVES_NOW - hour},
        "current": [], "currentHash": "H14",
    })).expect("directive set fixture");
    let store = crate::work_outline::directives_store::store_for(state, space, Some(project), cx);
    store.update(cx, |store, cx| store.seed_fixture(views, diff, vec![pair], Some(base), set, DIRECTIVES_NOW, cx));
}

/// Chats for the item page and Needs you previews (R12, R13): API's own chat
/// working on its branch, UI's chat waiting on the user, the Auth child's
/// chat idle, and Launch's Manager.
fn item_page_preview_chats() -> Vec<crate::work_outline::model::OutlineChat> {
    use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_AUTH, CHAT_UI};
    let now = crate::artifacts::model::now_ms();
    let chat = |id: &str, title: &str, status, branch: Option<&str>, model: &str, ago: i64| crate::work_outline::model::OutlineChat {
        id: id.into(),
        space_id: Some("s1".into()),
        parent_chat_id: None,
        title: title.into(),
        status,
        archived: false,
        stale: false,
        branch: branch.map(Into::into),
        harness: Some(model.into()),
        pr_number: None,
        visible: true,
        activity: now - ago,
        tool_failures: None,
        launch_role: None,
    };
    vec![
        chat(CHAT_API, "API worker", mast_proto::ChatIndicator::Working, Some("work/api-v2"), "claude-sonnet-5-5", 2 * 60_000),
        chat(CHAT_UI, "UI worker", mast_proto::ChatIndicator::AwaitingInput, Some("work/ui-v2"), "gpt-6.1-terra", 9 * 60_000),
        chat(CHAT_AUTH, "Auth endpoints", mast_proto::ChatIndicator::Idle, Some("work/auth"), "gemini-4-neon", 3 * 3_600_000),
        chat("preview-manager", "Launch Manager", mast_proto::ChatIndicator::Idle, Some("work/launch-v2"), "claude-opus-5-5", 40 * 60_000),
    ]
}

/// Launch as a project with a Manager, for the item page preview.
fn item_page_preview_snapshot(mut snapshot: mast_proto::WorkOutlineSnapshot) -> mast_proto::WorkOutlineSnapshot {
    use crate::work_outline::store::fixture_ids::LAUNCH;
    use mast_proto::StandingRoleKind;
    if let Some(project) = snapshot.items.iter_mut().find(|item| item.id == LAUNCH) {
        project.is_project = true;
    }
    snapshot.standing_roles.push(mast_proto::StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Manager, LAUNCH),
        role: StandingRoleKind::Manager,
        scope_item_id: LAUNCH.into(),
        current_chat_id: Some("preview-manager".into()),
        chain: vec!["preview-manager".into()],
        fallback_chain: Vec::new(),
        state: mast_proto::StandingRoleState::Idle,
        worker_model: None,
        read_only: None,
        disabled_at_ms: None,
    });
    snapshot
}

/// The long command in the Needs you preview's pending approval.
pub const NEEDS_YOU_LONG_COMMAND: &str = "set -euo pipefail
export CARGO_TARGET_DIR=/mnt/build/mast-target-b
cargo build -p mast-ui --release
cargo nextest run -p mast-ui --no-fail-fast
cargo clippy -p mast-ui --all-targets -- -D warnings
./scripts/ui-preview.sh needs-you --layouts minimal,compact,guided
./scripts/ui-flow.sh needs-you-answer-ask
rsync -a target/ui-preview/ ~/Work/mast-updates/previews/
echo done";

/// The global Needs you list with one request of each answerable kind from
/// chats with models and branches, wide enough for the origin column, and a
/// pending command approval long enough to meet the card height cap.
pub fn needs_you_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    use crate::work_outline::required_actions::{RequestScope, SpaceSnapshot};
    use crate::work_outline::required_actions_view::RequiredActionsList;
    use crate::work_outline::store::fixture_ids::{API, API_AUTH, CHAT_API, CHAT_AUTH, CHAT_UI, UI};
    use mast_proto::work_outline_user_actions::{RequestOption, UserActionKind, UserActionPriority};
    let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
    let now = crate::artifacts::model::now_ms();
    let request = |id: &str, item: &str, chat: &str, kind, priority, text: &str, options: Vec<RequestOption>, ago: i64| mast_proto::UserActionRequestView {
        id: id.into(),
        space_id: "s1".into(),
        work_item_id: item.into(),
        chat_id: chat.into(),
        text: text.into(),
        state: mast_proto::UserActionRequestState::Open,
        options,
        kind: Some(kind),
        priority,
        origin_kind: Default::default(),
        message_id: None,
        tool_call_id: None,
        info: None,
        links: Vec::new(),
        facts: Vec::new(),
        dedupe_key: None,
        created_by: None,
        created_at: now - ago,
        resolution: None,
        deduped: false,
        origin_chat_available: true,
    };
    let option = |id: &str, label: &str, recommended| RequestOption { id: id.into(), label: label.into(), detail: None, recommended };
    snapshot.user_action_requests = vec![
        request("ny-choose", UI, CHAT_UI, UserActionKind::Choose, Some(UserActionPriority::Blocking), "Which empty state should the Items table show?",
            vec![option("short", "One line", true), option("guide", "A line and a Start Chat button", false)], 9 * 60_000),
        request("ny-ask", API, CHAT_API, UserActionKind::Ask, Some(UserActionPriority::Blocking), "Should the v2 endpoints keep the v1 error codes?", Vec::new(), 4 * 60_000),
        request("ny-handoff", API_AUTH, CHAT_AUTH, UserActionKind::Handoff, None, "Auth endpoints are ready to merge", Vec::new(), 3 * 3_600_000),
        request("ny-notice", API, CHAT_API, UserActionKind::Notice, None, "Release tests passed on slot b", Vec::new(), 30 * 60_000),
    ];
    let state = directives_state(snapshot.clone(), None, cx);
    // A pending command approval long enough to meet the card height cap:
    // nine lines of script, closed at the layout's line count.
    state.update(cx, |state, _| {
        state.chats = vec![serde_json::from_value(serde_json::json!({
            "id": CHAT_UI, "deviceId": "local", "spaceId": "s1", "title": "UI worker",
            "archived": false, "createdAt": "2026-09-08T00:00:00Z",
            "lastMessagePreview": "I'll keep the Items table empty state to one line unless you want the Start Chat button."
        })).unwrap()];
        state.sessions = vec![mast_proto::Session {
            last_completed_turn: None, last_turn_tool_failures: None, todo_progress: None, job_wait: None,
            chat_id: CHAT_UI.into(), device_id: "local".into(), status: mast_proto::SessionStatus::AwaitingInput,
            started_at: None, updated_at: chrono::Utc::now(),
            awaiting_input: Some(mast_proto::AwaitingInput { request_id: "ny-approval".into(), questions: vec![mast_proto::UserInputQuestion {
                permission: None, id: "question".into(), header: "Approve command".into(),
                question: "Allow the release check script?".into(), options: vec!["Yes".into(), "No".into()], multi_select: false,
                approval_scope: Some(mast_proto::ApprovalScope::Visible), allow_custom: false,
                command_approval: Some(mast_proto::CommandApproval {
                    command: serde_json::Value::String(NEEDS_YOU_LONG_COMMAND.into()),
                    cwd: Some("~/Work/mast-ui-v2".into()),
                    reason: Some("Writes outside the workspace (target dir on /mnt)".into()),
                    sandbox_permissions: None,
                }),
            }] }),
        }];
    });
    // The origin card's tail: the last turns of each request's chat.
    state.update(cx, |state, _| {
        use mast_doc::{MessagePart, MessageRole, SessionMessageEntry};
        let entry = |id: &str, role, text: &str| SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![MessagePart::Text { id: format!("{id}-t"), text: text.into() }],
            created_at: 0,
            device_id: "local".into(),
            status: None,
            continuation_of: None,
        };
        for chat in [CHAT_UI, CHAT_API, CHAT_AUTH] {
            state.set_subagent_snapshot(
                chat.into(),
                vec![
                    entry("1", MessageRole::User, "Check the release script against the staging target before tagging."),
                    entry("2", MessageRole::Assistant, "The script writes its build output to /mnt, outside the workspace, so it needs approval."),
                    entry("3", MessageRole::User, "Go ahead once it's approved."),
                    entry("4", MessageRole::Assistant, "Waiting for your approval to run the release check."),
                ],
            );
        }
    });
    let list = cx.new(|cx| RequiredActionsList::new(state, RequestScope::Global, true, cx));
    list.update(cx, |list, _| {
        list.set_data(
            vec![SpaceSnapshot { space_id: "s1".into(), label: "Project".into(), snapshot: Arc::new(snapshot) }],
            Arc::new(item_page_preview_chats()),
        );
        list.set_panel_width(1100.0);
    });
    cx.new(|_| NeedsYouFixture { list, width: 1100.0 })
}

struct NeedsYouFixture {
    list: Entity<crate::work_outline::required_actions_view::RequiredActionsList>,
    width: f32,
}

impl gpui::Render for NeedsYouFixture {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{div, prelude::*, px};
        div().size_full().p(px(20.)).flex().child(div().w(px(self.width)).child(self.list.clone()))
    }
}

/// The Needs you panel with the project's directive review card: generation 7 to now, two new rows,
/// two dropped, one changed and fourteen carried.
pub fn needs_you_directives_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    use crate::work_outline::required_actions::{RequestScope, SpaceSnapshot};
    use crate::work_outline::required_actions_view::RequiredActionsList;
    let snapshot = directives_snapshot("s1");
    let state = directives_state(snapshot.clone(), None, cx);
    seed_directives_store(&state, "s1", crate::work_outline::store::fixture_ids::LAUNCH, cx);
    let list = cx.new(|cx| RequiredActionsList::new(state, RequestScope::Global, true, cx));
    list.update(cx, |list, _| {
        list.directive_cards_open = true;
        list.set_data(
            vec![SpaceSnapshot { space_id: "s1".into(), label: "Project".into(), snapshot: Arc::new(snapshot) }],
            Arc::new(Vec::new()),
        )
    });
    cx.new(|_| NeedsYouFixture { list, width: 740.0 })
}

struct DiffFixture {
    view: Entity<crate::work_outline::directive_diff::DirectiveDiffView>,
}

impl gpui::Render for DiffFixture {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{div, prelude::*, px};
        div().size_full().p(px(20.)).flex().justify_center().child(self.view.clone())
    }
}

/// The diff view of the same project: generation 7 to now with copy states, what the successor was
/// told and one "Which holds?" pair.
pub fn directive_diff_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    use crate::work_outline::store::fixture_ids::LAUNCH;
    let state = directives_state(directives_snapshot("s1"), None, cx);
    seed_directives_store(&state, "s1", LAUNCH, cx);
    let view = cx.new(|cx| {
        crate::work_outline::directive_diff::DirectiveDiffView::new(state, gpui::WeakEntity::new_invalid(), "s1".into(), LAUNCH.into(), cx)
    });
    cx.new(|_| DiffFixture { view })
}

/// A project page with the Directives section open: fifteen rows in force, two provisional and one
/// proposed, four rows with Show all, the retired disclosure and the skip-review row.
pub fn directives_details_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<impl Render + use<>> {
    outline_fixture_with(data_dir, DetailsPreview::Directives, cx)
}

/// The hand-off dialog over a project with directive changes since its last approved hand-off: the
/// block with its chips, rows and the "Accept all" checkbox checked.
pub fn hand_off_directives_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    hand_off_directives_fixture_with(data_dir, false, cx)
}

/// [`hand_off_directives_fixture`] with long directive text, for a small window.
pub fn hand_off_directives_long_fixture(data_dir: PathBuf, cx: &mut App) -> Entity<crate::shell::Shell> {
    hand_off_directives_fixture_with(data_dir, true, cx)
}

fn hand_off_directives_fixture_with(data_dir: PathBuf, long_text: bool, cx: &mut App) -> Entity<crate::shell::Shell> {
    use crate::work_outline::store::fixture_ids::API;
    let shell = chat_fixture_with(
        data_dir,
        |state, _| {
            let mut snapshot = outline_with_requests("fixture-space");
            if let Some(item) = snapshot.items.iter_mut().find(|item| item.id == API) {
                item.is_project = true;
            }
            state.set_work_outline_for_test(snapshot);
        },
        cx,
    );
    let (state, _) = shell.read(cx).fixture_boot_params();
    seed_directives_store_with(&state, "fixture-space", API, long_text, cx);
    shell.update(cx, |shell, cx| shell.fixture_snapshot_hand_off(cx));
    shell
}
