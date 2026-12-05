//! The tool catalog and its dispatch.
//!
//! Every tool is a thin composition of engine reads/writes from
//! [`Mast`]; the only logic that lives here is argument resolution (chat
//! by prefix, project by path), sender attribution, and the "how do I
//! deliver a message to a chat in this state" choice the composer makes
//! for humans.
//!
//! Agent mode (an engine-injected per-Run token): every call first
//! re-authenticates the token with the engine, and the Work Outline agent
//! tools are listed and forwarded to `AgentToolCall`. Agent mode is scoped to
//! the token's Chat, Space, and device:
//! - `create_chat` takes an idempotency key, derived from the call, the
//!   token's Chat and its Run (turn) when omitted (the Chat, message, and
//!   command ids derive from the token's Chat and that key, so a retry never
//!   creates a second Chat or Turn; a retry with other inputs is
//!   `operationConflict`), creates only children of the caller, in the
//!   token's Space on the token's device, with a cwd inside the Space or the
//!   caller's cwd, and a sandbox / approval mode never more permissive than
//!   the caller's;
//! - Communication reaches created chats and non-archived chats in the caller's
//!   item subtree or project; messages also reach the parent.
//!   Admins may send and read in their Space, subject to send sandbox limits.
//!   Respond and interrupt remain limited to direct children, including for admins;
//!   archive has separate restrictions;
//! - `list_projects` / `list_devices` list only the token's Space / device;
//!   `list_harnesses` / `list_models` (this device's capabilities) and
//!   `whoami` are unscoped.
//! - the personal assistant chat (`personal_assistant`, user-designated)
//!   reaches every chat of every Space with all the chat tools above, lists
//!   every Space and device, and creates chats in any Space or on any device
//!   (its sandbox and Auto still cap the new chat's).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mast_doc::SessionCommandPayload;
use mast_proto::agent_tools::{self, AgentOrigin, tools as agent_tool_names};
use mast_proto::{
    Chat, ChatConfig, ChatModelDisplay, HarnessId, ReasoningLevel, RunRequest, SandboxLevel,
    Session, SessionStatus, Space, UserInputAnswer,
};
use mast_rpc::methods;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mast::{HarnessInfo, Mast, TurnOutcome, resolve_chat_in, session_for, short};
use crate::transcript::{RenderOptions, RenderedMessage, cap_messages, render_entries};

pub(crate) mod tool_catalog;
use tool_catalog::{
    DIFF_TARGET_TOOLS, approved_build_catalog, artifact_catalog, catalog, diff_target_catalog,
    directive_catalog, friction_catalog, peer_catalog, work_outline_catalog,
};

/// Default and ceiling for the blocking waits.
const DEFAULT_WAIT: Duration = Duration::from_secs(600);
const MAX_WAIT: Duration = Duration::from_secs(3600);
/// MCP clients drop a tool call that is silent for about 1990 s, so a wait
/// returns `stillRunning` before that and the caller calls again.
const WAIT_CAP: Duration = Duration::from_secs(1500);
const DEFAULT_READ_CHAT_LIMIT: usize = 6;
const WAIT_REPLY_CHARS: usize = 2_000;
/// Largest text one message carries in a tool result (the tail is kept).
const MAX_MESSAGE_BYTES: usize = 24_000;
/// Largest combined message text in one tool result.
const MAX_RESULT_BYTES: usize = 48_000;
/// A session row older than this is not trusted to still be working
/// (the UI's staleness window): a crashed host must not read as busy forever.
const SESSION_STALE: chrono::Duration = chrono::Duration::seconds(45);

/// Where a delivery came from: the operation that makes a retry idempotent and
/// the agent chat that sent it.
#[derive(Clone, Copy, Default)]
struct DeliveryTrail<'a> {
    operation_id: Option<&'a str>,
    source: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

pub struct Tools {
    mast: Arc<Mast>,
}

/// The admin-only workflow pack tools; none takes an idempotency key (apply
/// consumes its preview and undo its receipt, so a retry changes nothing).
#[cfg(test)]
const WORKFLOW_PACK_TOOLS: [&str; 5] = [
    agent_tool_names::WORKFLOW_PACK_EXPORT,
    agent_tool_names::WORKFLOW_PACK_PREVIEW_IMPORT,
    agent_tool_names::WORKFLOW_PACK_APPLY,
    agent_tool_names::WORKFLOW_PACK_UNDO,
    agent_tool_names::WORKFLOW_PACK_RECEIPTS,
];

/// Whether `name` is an engine-side agent tool (`AgentToolCall`).
fn is_engine_agent_tool(name: &str) -> bool {
    matches!(name, "build_enqueue" | "build_status" | "build_list" | "build_wait" | "build_log" | "build_cancel")
        || name == mast_proto::mast_management::TOOL
        || agent_tool_names::WORK_OUTLINE.contains(&name)
        || agent_tool_names::ARTIFACTS.contains(&name)
        || agent_tool_names::DIRECTIVES.contains(&name)
        || agent_tool_names::APPROVED_BUILDS.contains(&name)
        || DIFF_TARGET_TOOLS.contains(&name)
        || name == agent_tool_names::REPORT_FRICTION
        || name == agent_tool_names::LIST_FRICTION
        || name == agent_tool_names::DISMISS_FRICTION
        || name == agent_tool_names::RUN_COMMAND
        || name == agent_tool_names::QUOTA_STATUS
        || name == agent_tool_names::COMMAND_STATUS
        || name == agent_tool_names::PEER_COMMAND_STATUS
        || name == agent_tool_names::AWAIT_BACKGROUND
        || name == agent_tool_names::HAND_OFF_ORCHESTRATOR
        || name == agent_tool_names::SWAP_WORKER
}

/// Split a render-check result into MCP content: every screenshot as an
/// `image` block (each preceded by a text label naming its viewport and
/// theme), the rest as structured data without the image bytes. Falls back to
/// the single `screenshot` field for engines that predate `screenshots`.
fn render_check_content(mut value: Value, with_images: bool) -> (Value, Vec<Value>) {
    let mut content = Vec::new();
    let Some(object) = value.as_object_mut() else {
        return (value, content);
    };
    if object.contains_key("renderUnavailable") {
        return (value, content);
    }
    let single = object.remove("screenshot");
    if !with_images {
        // Images are the bulk of the reply; errors and warnings stay.
        let mut omitted = single.is_some();
        if let Some(Value::Array(shots)) = object.get_mut("screenshots") {
            for shot in shots.iter_mut().filter_map(Value::as_object_mut) {
                omitted |= shot.remove("png").is_some();
                shot.insert("attached".into(), json!(false));
            }
        }
        if omitted {
            object.insert(
                "screenshotsOmitted".into(),
                json!("Older engines only: pass screenshots: true to attach the images. Current engines return PNG paths instead."),
            );
        }
        return (value, content);
    }
    let mime = |shot: &Value| {
        shot.get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("image/png")
            .to_owned()
    };
    let mut attached = false;
    if let Some(Value::Array(shots)) = object.get_mut("screenshots") {
        for shot in shots.iter_mut() {
            let Some(data) = shot.get("png").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let label = format!(
                "Screenshot: {} ({}x{}), {} theme",
                shot.get("viewport")
                    .and_then(Value::as_str)
                    .unwrap_or("viewport"),
                shot.get("width").and_then(Value::as_u64).unwrap_or(0),
                shot.get("height").and_then(Value::as_u64).unwrap_or(0),
                shot.get("theme")
                    .and_then(Value::as_str)
                    .unwrap_or("current"),
            );
            content.push(json!({ "type": "text", "text": label }));
            content.push(json!({ "type": "image", "data": data, "mimeType": "image/png" }));
            if let Some(shot) = shot.as_object_mut() {
                shot.remove("png");
                shot.insert("attached".into(), json!(true));
            }
            attached = true;
        }
    }
    if let Some(screenshot) = single {
        let mime = mime(&screenshot);
        if !attached && let Some(data) = screenshot.get("data").and_then(Value::as_str) {
            content.push(json!({ "type": "image", "data": data, "mimeType": mime }));
            attached = true;
        }
        if attached {
            object.insert(
                "screenshot".into(),
                json!({ "mimeType": mime, "attached": true }),
            );
        }
    }
    (value, content)
}

// ---- argument shapes ---------------------------------------------------------

#[derive(Deserialize)]
struct ChatArgs {
    chat: String,
}

#[derive(Deserialize)]
struct ListModelsArgs {
    harness: String,
}

#[derive(Deserialize, Default)]
struct ListChatsArgs {
    project: Option<String>,
    #[serde(default)]
    all_projects: bool,
    device: Option<String>,
    #[serde(default)]
    include_archived: bool,
    parent: Option<String>,
    #[serde(default)]
    workers: bool,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct CreateChatArgs {
    #[serde(alias = "idempotencyKey")]
    idempotency_key: Option<String>,
    #[serde(alias = "workItemId")]
    work_item_id: Option<String>,
    #[serde(default, alias = "newChat")]
    new_chat: bool,
    /// `"lead"`: start the child as a Lead of `workItemId` (Manager only).
    #[serde(default, alias = "standingRole")]
    standing_role: Option<String>,
    /// `"verifier"` or `"reviewer"`: the child reads the Verifier catalog. Narrowing only.
    #[serde(default)]
    role: Option<String>,
    /// With `standingRole: "lead"`: run the Lead on this paired device (its
    /// saved name). Your own engine admits it against the whole project.
    peer: Option<String>,
    /// The Space on that paired device (its id, from the device's list_projects).
    #[serde(default, alias = "peerProject")]
    peer_project: Option<String>,
    project: Option<String>,
    device: Option<String>,
    parent: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    #[serde(default, alias = "accountId")]
    account_id: Option<String>,
    reasoning: Option<String>,
    sandbox: Option<String>,
    #[serde(default, alias = "contextWindow")]
    context_window: Option<Value>,
    #[serde(default, alias = "autoApprove")]
    auto_approve: Option<bool>,
    title: Option<String>,
    branch: Option<String>,
    cwd: Option<String>,
    prompt: Option<String>,
    #[serde(default)]
    wait: bool,
    timeout_secs: Option<u64>,
}

/// The harness and model a `create_chat` names explicitly. A chat is reusable
/// only when it matches every pin that is set; an unset pin does not constrain
/// reuse, so a call that names neither reuses as before.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ReusePins {
    harness: Option<HarnessId>,
    model: Option<String>,
    /// The managed account the caller named. Forwarded to the engine, which
    /// authorizes it and decides reuse; not checked here.
    account_id: Option<String>,
}

impl ReusePins {
    /// Whether `chat` may be a reuse candidate. The explicit account is not
    /// checked here: the engine's claim keeps the candidate only when its own
    /// trusted pin is that account, and otherwise starts a fresh chat.
    fn admits(&self, chat: &Chat) -> bool {
        if self.harness.is_none() && self.model.is_none() {
            return true;
        }
        let Some(config) = chat.config.as_ref() else {
            return false;
        };
        self.harness.is_none_or(|harness| harness == config.harness)
            && self
                .model
                .as_deref()
                .is_none_or(|model| config.model.as_deref() == Some(model))
    }
}

#[derive(Deserialize)]
struct ReadChatArgs {
    chat: String,
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    include_reasoning: bool,
    include_tools: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    chat: String,
    text: String,
    mode: Option<String>,
    #[serde(default)]
    wait: bool,
    timeout_secs: Option<u64>,
    #[serde(skip)]
    operation_id: Option<String>,
    /// Queue the note as an instruction that sends nothing and wakes nobody;
    /// it rides the recipient's next delivery that starts or steers a turn.
    #[serde(default, alias = "holdUntilWork")]
    hold_until_work: bool,
    #[serde(default, alias = "idempotencyKey")]
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
struct ReportArgs {
    text: String,
    #[serde(rename = "finalHandback")]
    final_handback: Option<FinalHandbackArgs>,
    completion: Option<mast_proto::ReportCompletion>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FinalHandbackArgs {
    assignment_generation: String,
    idempotency_key: String,
    #[serde(default)]
    keep_chat: bool,
}

#[derive(Deserialize)]
struct WaitArgs {
    chat: String,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
struct ArchiveArgs {
    chat: String,
    archived: Option<bool>,
    #[serde(default)]
    force: bool,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct RespondArgs {
    chat: String,
    request_id: Option<String>,
    #[serde(default)]
    answers: Vec<AnswerArg>,
}

#[derive(Deserialize)]
struct AnswerArg {
    question_id: Option<String>,
    labels: Vec<String>,
}

/// Whether a tool error is about its arguments (a parse failure or an
/// `invalid` refusal), so it should carry the tool's usage.
fn is_argument_error(error: &str) -> bool {
    [
        "invalid arguments",
        "missing field",
        "unknown field",
        "invalid type",
        "agent-tools/invalid",
        "artifact/invalid",
        "work-outline/invalid",
    ]
    .iter()
    .any(|marker| error.contains(marker))
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))
}

fn wait_duration(secs: Option<u64>) -> Duration {
    secs.map(Duration::from_secs)
        .unwrap_or(DEFAULT_WAIT)
        .min(MAX_WAIT)
        .min(WAIT_CAP)
}

fn wait_was_capped(secs: Option<u64>) -> bool {
    secs.is_some_and(|s| Duration::from_secs(s.min(MAX_WAIT.as_secs())) > WAIT_CAP)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn parse_enum<T: serde::de::DeserializeOwned>(what: &str, raw: &str) -> Result<T, String> {
    serde_json::from_value(Value::String(raw.trim().to_owned()))
        .map_err(|_| format!("unknown {what}: {raw:?}"))
}

// ---- summaries ---------------------------------------------------------------

/// Live posture of one chat as the tools report it.
fn status_of(session: Option<&Session>) -> (String, Option<i64>) {
    let Some(session) = session else {
        return ("idle".into(), None);
    };
    let age = chrono::Utc::now() - session.updated_at;
    let stale = age > SESSION_STALE;
    let label = match session.status {
        SessionStatus::Working if stale => "working (stale — host may be offline)",
        SessionStatus::Working => "working",
        SessionStatus::AwaitingInput => "awaitingInput",
        SessionStatus::Errored => "errored",
        SessionStatus::Idle => "idle",
    };
    (label.into(), Some(age.num_seconds().max(0)))
}

/// Whether `run_command` will run for this chat, mirroring the engine's
/// check: read-only chats never run it, and an Ask chat refuses it because
/// it would have to ask. Managers and Leads have their own refusals, which
/// the engine reports when called.
fn run_command_access(config: Option<&mast_proto::ChatConfig>) -> Value {
    let Some(config) = config else {
        return Value::Null;
    };
    let (available, note) = if config.sandbox == mast_proto::SandboxLevel::ReadOnly {
        (false, "run_command refuses in a read-only chat.")
    } else if config.auto_approve || !mast_harness::capabilities(config.harness).approval_prompts {
        (true, "run_command runs commands without asking.")
    } else if config.approval_rules {
        (
            true,
            "Rules mode: run_command runs only commands your Mast permission rules or Mast's default read-only rules allow; anything else is refused, so use your harness shell for it.",
        )
    } else {
        (
            false,
            "Ask mode: run_command refuses every command here because it would have to ask. Run commands in your harness shell instead.",
        )
    };
    json!({ "available": available, "note": note })
}

fn summarize_chat(chat: &Chat, spaces: &[Space], sessions: &[Session]) -> Value {
    let space = chat
        .space_id
        .as_deref()
        .and_then(|id| spaces.iter().find(|s| s.id == id));
    let session = session_for(sessions, chat);
    let (status, status_age) = status_of(session.as_ref());
    json!({
        "id": chat.id,
        "url": mast_proto::session_link::session_link(&chat.id),
        "title": chat.title,
        "project": space.map(|s| json!({
            "id": s.id,
            "name": s.display_name(),
            "path": s.path,
        })),
        "deviceId": chat.device_id,
        "cwd": chat.cwd.clone().or_else(|| space.map(|s| s.path.clone())),
        "branch": chat.branch,
        "harness": chat.config.as_ref().map(|c| c.harness),
        // `model` is what ran when the harness reported it, else what the chat
        // is configured to use (`modelIsActual` says which); null = harness
        // default decides.
        "model": match chat.model_display() {
            ChatModelDisplay::Actual { actual, .. } => Some(actual),
            ChatModelDisplay::Configured(model) => Some(model),
            ChatModelDisplay::Default => None,
        },
        "modelIsActual": matches!(chat.model_display(), ChatModelDisplay::Actual { .. }),
        "actualModel": chat.actual_model,
        "configuredModel": chat.config.as_ref().and_then(|c| c.model.clone()),
        "reasoning": chat.config.as_ref().and_then(|c| c.reasoning),
        "contextWindow": chat.config.as_ref().and_then(|c| c.model_options.get("contextWindow")),
        "autoApprove": chat.config.as_ref().is_some_and(|c| c.auto_approve),
        "archived": chat.archived,
        "parentChatId": chat.parent_chat_id,
        "status": status,
        "awaitingInput": session.as_ref().and_then(|s| s.awaiting_input.as_ref()),
        "lastTurnToolFailures": session.as_ref().and_then(|s| s.last_turn_tool_failures.as_ref()),
        "statusAgeSecs": status_age,
        "lastMessageAt": chat.last_message_at,
        "lastMessagePreview": chat.last_message_preview,
        "createdAt": chat.created_at,
    })
}

/// The tools that take a `peer` argument: with it they run against that paired
/// device, through this server's own engine.
const PEER_ROUTED_TOOLS: [&str; 16] = [
    "list_devices", "list_projects", "list_harnesses", "list_models", "list_chats", "get_chat", "create_chat",
    "read_chat", "send_message", "report_to_parent", "wait_for_turn", "interrupt_chat", "respond_to_input",
    "archive_chat", "peer_push_branch", "peer_fetch_branch",
];

/// The routed tools that write on the paired device. A direct registration of the
/// device does not offer them.
const PEER_WRITE_TOOLS: [&str; 7] = [
    "create_chat", "send_message", "report_to_parent", "interrupt_chat", "respond_to_input", "archive_chat",
    "peer_push_branch",
];

/// The `peer` argument of a routed tool, removed from `args`. A Lead's `create_chat`
/// keeps its own `peer`: it names where the Lead runs, and the engine launches it.
fn take_peer_argument(name: &str, args: &mut Value) -> Result<Option<String>, String> {
    if !PEER_ROUTED_TOOLS.contains(&name) {
        return Ok(None);
    }
    let Some(object) = args.as_object_mut() else {
        return Ok(None);
    };
    if name == "create_chat" && matches!(object.get("standingRole").and_then(Value::as_str), Some("lead" | "coordinator")) {
        return Ok(None);
    }
    match object.get("peer") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(peer)) if !peer.trim().is_empty() => {
            let peer = peer.trim().to_owned();
            object.remove("peer");
            Ok(Some(peer))
        }
        Some(_) => Err("peer must be the saved name of a paired device".into()),
    }
}

fn add_peer_property(def: &mut ToolDef) {
    let Some(properties) = def.input_schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    properties.entry("peer").or_insert_with(|| {
        json!({
            "type": "string"
        })
    });
}

/// A direct registration's tool text, with where its writes went.
fn with_peer_route_note(name: &'static str, description: &'static str) -> &'static str {
    static NOTED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<&'static str, &'static str>>> =
        std::sync::OnceLock::new();
    let mut noted = NOTED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    noted.entry(name).or_insert_with(|| {
        let text = format!("{description} Peer writes go through the `peer` argument of the `mast-agent` server; this registration only reads.");
        Box::leak(text.into_boxed_str())
    })
}

/// `heldUpdates` for a chat summary: `{count, reports, reason, oldestAgeSecs,
/// nextDeliveryAtMs}`, or `None` when nothing is held.
fn held_updates_summary(status: &mast_proto::WakeStatus, now_ms: i64) -> Option<Value> {
    let oldest = status.held.iter().map(|event| event.at_ms).min()?;
    let reports = status.held.iter()
        .filter(|event| event.kind == mast_proto::WakeEventKind::WorkerReport)
        .count();
    Some(json!({
        "count": status.held.len(),
        "reports": reports,
        "reason": status.hold_reason,
        "oldestAgeSecs": (now_ms - oldest).max(0) / 1000,
        "nextDeliveryAtMs": status.next_delivery_at_ms,
    }))
}

/// Add `archivable` and `reason` to a chat summary when the engine rated it.
fn with_archivable(
    mut summary: Value,
    info: &std::collections::HashMap<String, Value>,
    id: &str,
) -> Value {
    if let Some(verdict) = info.get(id) {
        summary["archivable"] = verdict["archivable"].clone();
        summary["archivableReason"] = verdict["reason"].clone();
    }
    summary
}

fn last_pending_input(messages: &[RenderedMessage]) -> Option<Value> {
    messages.iter().rev().find_map(|m| m.pending_input.clone())
}

// ---- dispatch ----------------------------------------------------------------

impl Tools {
    pub fn new(mast: Arc<Mast>) -> Self {
        Self { mast }
    }

    pub(crate) async fn catalog_role(&self) -> anyhow::Result<Option<mast_proto::AgentRoleProfile>> {
        Ok(self.mast.authenticate().await?.and_then(|origin| origin.catalog_role))
    }

    /// The caller's role and personal-assistant designation, for catalog filtering.
    pub(crate) async fn catalog_identity(&self) -> anyhow::Result<tool_catalog::CatalogIdentity> {
        Ok(tool_catalog::CatalogIdentity::of(self.mast.authenticate().await?.as_ref()))
    }

    /// The original tools, plus the Work Outline agent tools when the
    /// engine injected this server with a token.
    pub fn list(&self) -> Vec<ToolDef> {
        let mut defs = catalog();
        if self.mast.is_direct_peer() {
            // A direct registration of a paired device reads there and writes nothing:
            // the peer refuses its writes, so they are not offered.
            defs.retain(|def| !PEER_WRITE_TOOLS.contains(&def.name));
            defs.extend(peer_catalog().into_iter().filter(|def| def.name == "peer_fetch_branch"));
            for def in &mut defs {
                def.description = with_peer_route_note(def.name, def.description);
            }
        } else if self.mast.has_token() {
            defs.extend(peer_catalog());
            for def in defs.iter_mut().filter(|def| PEER_ROUTED_TOOLS.contains(&def.name)) {
                add_peer_property(def);
            }
        }
        if self.mast.has_token() {
            defs.extend(work_outline_catalog());
            defs.extend(artifact_catalog());
            defs.extend(diff_target_catalog());
            defs.extend(friction_catalog());
            defs.extend(directive_catalog());
            defs.extend(approved_build_catalog());
            let catalog = mast_proto::mast_management::operations();
            let methods: Vec<_> = catalog
                .as_object()
                .expect("management catalog")
                .keys()
                .collect();
            defs.push(ToolDef {
                name: mast_proto::mast_management::TOOL,
                description: "View and manage Mast across all Spaces as the user-designated personal assistant. Call with {} first for supported methods and parameter examples. Reads return current snapshots. Covers scheduled-task details, editing, enabling/disabling, history and manual re-runs; sessions, sidebar groups and pins; Spaces, devices, Work Outline items/instructions/settings, project actions, harnesses, wake and title settings, friction and session links. Use existing chat tools for transcripts, messages and running work. Ordinary chats cannot use this tool; every call rechecks the designation. Read current details before replacing them; preserve fields you are not changing. Reuse operationId for retries of the same write, and use a new one for each new action.",
                input_schema: json!({"type":"object", "properties": {
                    "method":{"type":"string", "enum":methods},
                    "params":{"type":"object", "description":"Parameters from the guide returned by an empty mast_manage call; desktop RPC wire shapes."},
                    "view":{"type":"object", "description":"Trim the reply. Replies over 64 KB are otherwise replaced by a shape summary. path: dot path into the reply (array segments take an index or an element id, e.g. items.ITEM_ID). match: equality on array element fields (e.g. {\"taskId\":\"T\"}). fields: top-level keys to keep. limit/offset: page arrays (nextOffset says where to continue). maxBytes: raise the cap, at most 524288. full: true returns the whole value uncapped. An over-cap reply carries `retry` with the exact view to send. Example for one task's latest runs: {\"path\":\"runs\",\"match\":{\"taskId\":\"T\"},\"limit\":3,\"fields\":[\"id\",\"state\",\"finishedAt\"]}.", "properties":{"path":{"type":"string"},"match":{"type":"object"},"fields":{"type":"array","items":{"type":"string"}},"limit":{"type":"integer","minimum":1},"offset":{"type":"integer","minimum":0},"maxBytes":{"type":"integer","minimum":1024,"maximum":524288},"full":{"type":"boolean"}}}
                }, "additionalProperties":false}),
            });
        }
        defs
    }

    pub fn has(&self, name: &str) -> bool {
        self.list().iter().any(|t| t.name == name)
    }

    /// `Ok` is the tool's structured result; `Err` is a message the model
    /// should read (surfaced as `isError`, never as a protocol error).
    ///
    /// With a token, every call (reads included) first re-authenticates it:
    /// once the Run that received it ends, nothing works.
    pub async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        Box::pin(self.call_with_content(name, args))
            .await
            .map(|(value, _)| value)
    }

    /// [`Self::call`] plus extra MCP content blocks (the render check's
    /// screenshot as an `image` block).
    pub async fn call_with_content(
        &self,
        name: &str,
        args: Value,
    ) -> Result<(Value, Vec<Value>), String> {
        if name == agent_tool_names::ARTIFACT_RENDER_CHECK {
            let mut args = args;
            let with_images = args
                .as_object_mut()
                .and_then(|a| a.remove("screenshots"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let value = self
                .mast
                .agent_tool(name, args)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(render_check_content(value, with_images));
        }
        Box::pin(self.call_value(name, args))
            .await
            .map(|value| (value, Vec::new()))
    }

    /// Run one tool. Guessed argument names are normalised first (one place:
    /// `agent_tools::normalize_arguments`), and every argument error lists
    /// the tool's required parameters and an example call: from the shared
    /// usage table when the tool has an entry (engine tools add theirs
    /// engine-side), else from the tool's input schema.
    async fn call_value(&self, name: &str, args: Value) -> Result<Value, String> {
        let args = agent_tools::normalize_arguments(name, &args);
        Box::pin(self.call_normalized(name, args))
            .await
            .map_err(|error| self.with_argument_usage(name, error))
    }

    fn with_argument_usage(&self, name: &str, error: String) -> String {
        if !is_argument_error(&error) || error.contains("\nUsage of ") {
            return error;
        }
        if agent_tools::usage_of(name).is_some() {
            return agent_tools::with_usage(name, &error);
        }
        let schema = self
            .list()
            .into_iter()
            .chain(peer_catalog())
            .find(|tool| tool.name == name)
            .map(|tool| tool.input_schema);
        match schema {
            Some(schema) => format!("{error}\n{}", tool_catalog::schema_usage(name, &schema)),
            None => error,
        }
    }

    async fn call_normalized(&self, name: &str, mut args: Value) -> Result<Value, String> {
        // `peer` runs the tool against a paired device through this server's own
        // engine: the Run token is checked there, and a write is recorded there.
        let names_peer = PEER_ROUTED_TOOLS.contains(&name) && args.get("peer").is_some_and(|peer| !peer.is_null());
        if names_peer && self.catalog_role().await.map_err(|e| e.to_string())? == Some(mast_proto::AgentRoleProfile::Verifier) {
            return Err("a Verifier reads on this device only: it cannot use the `peer` argument".into());
        }
        if let Some(peer) = take_peer_argument(name, &mut args)? {
            let view = Mast::peer_view(self.mast.clone(), &peer).map_err(|e| e.to_string())?;
            return Box::pin(Tools::new(Arc::new(view)).call_normalized(name, args)).await;
        }
        if matches!(name, "peer_push_branch" | "peer_fetch_branch") && self.mast.has_token() && !self.mast.is_peer() {
            return Err(format!("{name} needs `peer`: the saved name of the paired device"));
        }
        // `mast_manage` is listed only for the personal assistant (C11), so
        // other chats are refused here before the call reaches the engine.
        if name == mast_proto::mast_management::TOOL && !self.catalog_identity().await.map_err(|e| e.to_string())?.personal_assistant {
            return Err("tool is not available to this role".into());
        }
        // `AgentToolCall` authenticates the token itself: one round trip.
        if is_engine_agent_tool(name) {
            return self
                .mast
                .agent_tool(name, args)
                .await
                .map_err(|e| e.to_string());
        }
        let origin = self.mast.authenticate().await.map_err(|e| e.to_string())?;
        let origin = origin.as_ref();
        if !tool_catalog::tool_visible_to(tool_catalog::CatalogIdentity::of(origin), name) {
            return Err("tool is not available to this role".into());
        }
        // `create_chat` and `send_message` without a key get one derived from
        // the call, the chat and the turn (engine tools derive engine-side).
        if let Some(origin) = origin {
            agent_tools::fill_turn_idempotency_key(name, &origin.chat_id, &origin.run_id, &mut args);
        }
        let result = match name {
            "whoami" => self.whoami(origin).await,
            "list_devices" => self.list_devices(origin).await,
            "list_projects" => self.list_projects(origin).await,
            "list_harnesses" => self.list_harnesses().await,
            "list_models" => self.list_models(parse(args)?).await,
            "model_stats" => self.mast.call(methods::GET_MODEL_STATS, json!({})).await,
            "refetch_pricing" => self.mast.call(methods::REFETCH_PRICING, json!({})).await,
            "list_chats" => self.list_chats(origin, parse(args)?).await,
            "get_chat" => self.get_chat(origin, parse(args)?).await,
            "create_chat" => Box::pin(self.create_chat(origin, parse(args)?)).await,
            "read_chat" => self.read_chat(origin, parse(args)?).await,
            "send_message" => self.send_message(origin, parse(args)?).await,
            "report_to_parent" => self.report_to_parent(origin, parse(args)?).await,
            "wait_for_turn" => self.wait_for_turn(origin, parse(args)?).await,
            "interrupt_chat" => self.interrupt_chat(origin, parse(args)?).await,
            "respond_to_input" => self.respond_to_input(origin, parse(args)?).await,
            "archive_chat" => self.archive_chat(origin, parse(args)?).await,
            // Their errors carry the cause in the chain (a refused bundle, a
            // missing base); show all of it.
            "peer_push_branch" if self.mast.is_peer() => {
                return crate::peer_git::push_branch(&self.mast, parse(args)?)
                    .await
                    .map_err(|e| format!("{e:#}"));
            }
            "peer_fetch_branch" if self.mast.is_peer() => {
                return crate::peer_git::fetch_branch(&self.mast, parse(args)?)
                    .await
                    .map_err(|e| format!("{e:#}"));
            }
            other => return Err(format!("unknown tool: {other}")),
        };
        result.map_err(|e| e.to_string())
    }

    /// A chat a paired device created here keeps its parent in the peer
    /// registry, so `parentChatId` is null while its reports still reach that
    /// parent. Say so on the summary instead of leaving it to read as "no parent".
    async fn with_remote_parent(&self, mut summary: Value, chat: &Chat) -> Value {
        if chat.parent_chat_id.is_some() || self.mast.is_peer() {
            return summary;
        }
        let remote = self.mast.call(methods::GET_REMOTE_PARENT, json!({ "chatId": chat.id })).await
            .ok().and_then(|reply| reply.get("remoteParent").cloned()).filter(|v| !v.is_null());
        if let Some(remote) = remote {
            summary["remoteParent"] = remote;
            summary["remoteParentNote"] = json!(
                "Created by a paired device: parentChatId is null here by design. \
                 report_to_parent works and reaches the chat in remoteParent on that device."
            );
        }
        summary
    }

    /// Worker updates this engine holds for `chat_id` (it is their parent):
    /// how many, why, and how old, so an orchestrator can see reports that
    /// have not reached it yet. `None` when nothing is held or on a peer.
    async fn held_updates(&self, chat_id: &str) -> Option<Value> {
        if self.mast.is_peer() {
            return None;
        }
        let reply = self.mast.call(methods::GET_WAKE_STATUS, json!({ "chatId": chat_id })).await.ok()?;
        let status: mast_proto::WakeStatus = serde_json::from_value(reply).ok()?;
        held_updates_summary(&status, chrono::Utc::now().timestamp_millis())
    }

    async fn whoami(&self, origin: Option<&AgentOrigin>) -> anyhow::Result<Value> {
        let local_device = self.mast.local_device_id().await?;
        let engine = self.mast.engine_info().await.unwrap_or(Value::Null);
        let mut run_command = Value::Null;
        let chat = match origin {
            Some(origin) => match self.mast.resolve_chat(&origin.chat_id).await {
                Ok(chat) => {
                    let (spaces, sessions) =
                        tokio::try_join!(self.mast.spaces(), self.mast.sessions())?;
                    run_command = run_command_access(chat.config.as_ref());
                    let summary = summarize_chat(&chat, &spaces, &sessions);
                    self.with_remote_parent(summary, &chat).await
                }
                Err(_) => json!({ "id": origin.chat_id }),
            },
            None => Value::Null,
        };
        Ok(json!({
            "chat": chat,
            "runCommand": run_command,
            "authenticated": origin.is_some(),
            "originDeviceId": origin.map(|o| o.device_id.clone()),
            "runId": origin.map(|o| o.run_id.clone()),
            "adminSpaceId": origin.and_then(|o| o.admin_space_id.clone()),
            "personalAssistant": origin.is_some_and(|o| o.personal_assistant),
            "mastManager": origin.map(|o| json!({
                "enabled": o.mast_manager_enabled,
                "designated": o.personal_assistant,
            })),
            "managerScopeItemId": origin.and_then(|o| o.manager_scope_item_id.clone()),
            "managementTools": if origin.is_some_and(|o| o.personal_assistant) {
                json!([mast_proto::mast_management::TOOL])
            } else {
                json!([])
            },
            "localDeviceId": local_device,
            "workspaceScope": engine.get("workspaceScope").cloned().unwrap_or(Value::Null),
            "workOutlineTools": visible_tools(origin, &agent_tool_names::WORK_OUTLINE),
            "artifactTools": visible_tools(origin, &agent_tool_names::ARTIFACTS),
            "note": if origin.is_some_and(|o| leaf_role(o.catalog_role)) {
                "Messages you send are attributed to this chat. Your role's catalog \
                 (tools/list) is the full set of Mast tools you can call; report to your \
                 parent with report_to_parent. A chat a paired device created here shows \
                 parentChatId null and a remoteParent instead: report_to_parent still \
                 reaches that chat on the device."
            } else if origin.is_some() {
                "Messages you send are attributed to this chat; it cannot message itself. \
                 A chat a paired device created here shows parentChatId null and a \
                 remoteParent instead: report_to_parent still works and reaches that \
                 chat on the device. \
                 You can reach only the chats you created (plus read this one), and \
                 create_chat works only in this chat's Space, never with a wider \
                 sandbox than this chat's. Mutating Work Outline tools and create_chat \
                 take an optional idempotency key (derived per turn when omitted). Admin chats (user-granted, per Space, expiring) \
                 also reach every chat and item of their Space; see adminSpaceId. The chat \
                 holding a project's manager role (see managerScopeItemId; no expiry, it \
                 moves with the role on hand-off) reaches every chat and item inside that \
                 project, and no other project. The \
                 personal assistant chat (user-designated; see personalAssistant) reaches \
                 every chat in every Space with every chat tool, and create_chat works \
                 in any Space or on any device, still never wider than this chat's sandbox. \
                 The personal assistant can also use mast_manage to inspect and edit \
                 scheduled tasks, trigger re-runs, organize sessions into sidebar groups \
                 and pins, and manage Mast across Spaces; call it with {} for its guide."
            } else {
                "Not running inside a chat: messages are sent without attribution."
            },
        }))
    }

    async fn list_devices(&self, origin: Option<&AgentOrigin>) -> anyhow::Result<Value> {
        let (mut devices, local) =
            tokio::try_join!(self.mast.devices(), self.mast.local_device_id())?;
        if let Some(origin) = origin.filter(|o| !o.personal_assistant) {
            devices.retain(|d| d.id == origin.device_id);
        }
        Ok(json!({
            "devices": devices.iter().map(|d| json!({
                "id": d.id,
                "name": d.name,
                "platform": d.platform,
                "local": d.id == local,
                "lastSeenAt": d.last_seen_at,
                "version": d.version,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_projects(&self, origin: Option<&AgentOrigin>) -> anyhow::Result<Value> {
        let (mut spaces, devices) = tokio::try_join!(self.mast.spaces(), self.mast.devices())?;
        if let Some(origin) = origin.filter(|o| !o.personal_assistant) {
            spaces.retain(|s| s.id == origin.space_id);
        }
        let device_name = |id: &str| devices.iter().find(|d| d.id == id).map(|d| d.name.clone());
        Ok(json!({
            "projects": spaces.iter().map(|s| json!({
                "id": s.id,
                "name": s.display_name(),
                "path": s.path,
                "deviceId": s.device_id,
                "deviceName": device_name(&s.device_id),
                "git": s.git_detected,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_harnesses(&self) -> anyhow::Result<Value> {
        let harnesses = self.mast.harnesses().await?;
        Ok(json!({
            "harnesses": harnesses.iter().map(|h| json!({
                "id": h.id,
                "name": h.name,
                "available": h.available(),
                "installed": h.installed,
                "steersMidTurn": h.steers_mid_turn(),
                "reasoningLevels": h.reasoning_levels,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_models(&self, args: ListModelsArgs) -> anyhow::Result<Value> {
        let harness: HarnessId =
            parse_enum("harness", &args.harness).map_err(anyhow::Error::msg)?;
        let models = self.mast.models(harness).await?;
        Ok(json!({
            "harness": harness,
            "models": models.iter().map(|m| json!({
                "id": m.id,
                "label": m.label,
                "description": m.description,
                "reasoningLevels": m.reasoning_levels,
            })).collect::<Vec<_>>()
        }))
    }

    async fn list_chats(
        &self,
        origin: Option<&AgentOrigin>,
        args: ListChatsArgs,
    ) -> anyhow::Result<Value> {
        let (mut chats, spaces, sessions) = tokio::try_join!(
            self.mast.chats(),
            self.mast.spaces(),
            self.mast.sessions()
        )?;
        if let Some(origin) = origin.filter(|o| !o.personal_assistant) {
            let scope = if args.workers {
                self.archive_info(&[]).await.unwrap_or_default()
            } else {
                Default::default()
            };
            if origin.manager_scope_item_id.is_some() {
                // A project manager sees only its project, never its other routes.
                let managed = self.manager_chat_ids(origin).await;
                chats.retain(|c| c.id == origin.chat_id || managed.contains(&c.id));
            } else {
                chats.retain(|c| reachable(origin, c, true, true) || scope.contains_key(&c.id));
            }
        }
        if let Some(project) = args.project.as_deref() {
            let space = self.mast.resolve_space(project).await?;
            chats.retain(|c| c.space_id.as_deref() == Some(space.id.as_str()));
        } else if let Some(origin) = origin.filter(|o| !o.personal_assistant && !args.all_projects) {
            chats.retain(|c| c.space_id.as_deref() == Some(origin.space_id.as_str()));
        }
        if args.device.is_some() {
            let device = self.mast.resolve_device_id(args.device.as_deref()).await?;
            chats.retain(|c| c.device_id == device);
        }
        // Predecessors of a standing role stay readable by id (`read_chat`)
        // but are never listed, archived or not.
        chats.retain(|c| !c.is_standing_role_predecessor());
        if !args.include_archived {
            chats.retain(|c| !c.archived);
        }
        if let Some(parent) = args.parent.as_deref() {
            let parent = self.reach_chat(origin, parent, Reach::SelfOrChild).await?;
            chats.retain(|c| c.parent_chat_id.as_deref() == Some(parent.id.as_str()));
        }
        chats.sort_by(|a, b| {
            let a_at = a.last_message_at.unwrap_or(a.created_at);
            let b_at = b.last_message_at.unwrap_or(b.created_at);
            b_at.cmp(&a_at)
        });
        let total = chats.len();
        let limit = args.limit.unwrap_or(50).clamp(1, 500);
        let page: Vec<&Chat> = chats.iter().take(limit).collect();
        let info = self.chat_archive_info(origin, &page).await;
        Ok(json!({
            "total": total,
            "chats": page.iter()
                .map(|c| with_archivable(summarize_chat(c, &spaces, &sessions), &info, &c.id))
                .collect::<Vec<_>>()
        }))
    }

    async fn get_chat(
        &self,
        origin: Option<&AgentOrigin>,
        args: ChatArgs,
    ) -> anyhow::Result<Value> {
        let chat = self
            .reach_chat(origin, &args.chat, Reach::SelfOrChild)
            .await?;
        let (spaces, sessions, entries) = tokio::try_join!(
            self.mast.spaces(),
            self.mast.sessions(),
            self.mast.transcript(&chat.id)
        )?;
        let rendered = render_entries(&entries, RenderOptions::default());
        let info = self.chat_archive_info(origin, &[&chat]).await;
        let mut summary =
            with_archivable(summarize_chat(&chat, &spaces, &sessions), &info, &chat.id);
        summary = self.with_remote_parent(summary, &chat).await;
        if let Some(held) = self.held_updates(&chat.id).await {
            summary["heldUpdates"] = held;
        }
        summary["messageCount"] = json!(rendered.len());
        let transcript_input = last_pending_input(&rendered).unwrap_or(Value::Null);
        if self.mast.is_peer() {
            // The transcript can retain a pending chip while the host is already
            // working again. Pairing permits reading it, but the live session is
            // the source of truth for whether this request is still actionable.
            let live = json!(mast_proto::view::live_awaiting_input(
                &chat,
                &sessions,
                chrono::Utc::now(),
            ));
            if !transcript_input.is_null() && transcript_input["requestId"] != live["requestId"] {
                summary["transcriptPendingInput"] = transcript_input;
            }
            summary["awaitingInput"] = live.clone();
            summary["pendingInput"] = live;
        } else {
            summary["pendingInput"] = transcript_input;
        }
        summary["lastMessage"] = rendered.last().map(|m| json!(m)).unwrap_or(Value::Null);
        Ok(summary)
    }

    async fn reusable_chat(
        &self,
        origin: &AgentOrigin,
        item: &str,
        harnesses: &[HarnessInfo],
        pins: &ReusePins,
    ) -> anyhow::Result<Option<(Chat, String)>> {
        let outline = self.mast.agent_tool(agent_tool_names::READ_SUBTREE,
            json!({"workItemId": item, "maxDepth": 0, "includeCompleted": true, "includeLaunchChatIds": true})).await?;
        let ids: std::collections::HashSet<&str> = outline["launchChatIds"]
            .as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let (chats, sessions) = tokio::try_join!(self.mast.chats(), self.mast.sessions())?;
        Ok(chats.into_iter()
            .filter(|chat| !chat.archived && chat.id != origin.chat_id && ids.contains(chat.id.as_str()))
            .filter(|chat| pins.admits(chat))
            .filter_map(|chat| {
                let session = session_for(&sessions, &chat);
                let (status, _) = status_of(session.as_ref());
                let recent = chrono::Utc::now() - chat.last_message_at.unwrap_or(chat.created_at)
                    <= chrono::Duration::days(3);
                if !(status.starts_with("working") || status == "awaitingInput" || (status == "idle" && recent)) {
                    return None;
                }
                let mode = match status.as_str() {
                    "working" if harnesses.iter().find(|h| Some(h.id) == chat.config.as_ref().map(|c| c.harness))
                        .is_some_and(HarnessInfo::steers_mid_turn) => "steer",
                    "working" => "queue",
                    "awaitingInput" => "awaitingInput",
                    _ => "run",
                };
                Some((chat, mode.to_owned()))
            })
            .max_by_key(|(chat, _)| chat.last_message_at.unwrap_or(chat.created_at)))
    }

    async fn reuse_chat(
        &self,
        origin: &AgentOrigin,
        claim: &Value,
        work_item_id: Option<&str>,
        args: &CreateChatArgs,
        operation_id: String,
    ) -> anyhow::Result<Value> {
        let existing_id = claim["reuseChatId"].as_str().expect("claimed chat id");
        let chat = self.reach_chat(Some(origin), existing_id, Reach::MessageScope).await?;
        check_existing_posture(&chat, args)?;
        let sessions = self.mast.sessions().await?;
        let (status, _) = status_of(session_for(&sessions, &chat).as_ref());
        let mut result = json!({"chatId": chat.id, "status": status, "workItemId": work_item_id,
            "reusedExisting": true, "replayed": claim["replayed"]});
        if let Some(prompt) = args.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
            if status == "awaitingInput" && claim["replayed"] != true {
                anyhow::bail!("chat is waiting for an answer; use respond_to_input");
            }
            let sent = Box::pin(self.send_message(Some(origin), SendArgs {
                chat: existing_id.to_owned(), text: prompt.to_owned(), mode: Some("deferred_auto".to_owned()),
                wait: args.wait, timeout_secs: args.timeout_secs, operation_id: Some(operation_id),
                hold_until_work: false, idempotency_key: None,
            })).await?;
            result["sent"] = sent["sent"].clone();
            if args.wait {
                result["turn"] = sent["turn"].clone();
            }
        }
        Ok(result)
    }

    /// The sandbox a new child gets, never wider than its caller's. A Lead's
    /// stored sandbox caps its workers; a Lead stored read-only may still start
    /// children up to workspace-write (the engine re-checks it). Out of
    /// `create_chat`: its frame sits near the debug worker-stack budget.
    #[inline(never)]
    async fn child_sandbox(
        &self,
        agent_mode: bool,
        caller: Option<&Chat>,
        requested_sandbox: Option<SandboxLevel>,
    ) -> anyhow::Result<SandboxLevel> {
        let Some(caller) = caller else {
            return Ok(requested_sandbox.unwrap_or(SandboxLevel::WorkspaceWrite));
        };
        let caller_is_lead = agent_mode
            && caller.config.as_ref().is_some_and(|c| c.sandbox == SandboxLevel::ReadOnly)
            && self.caller_is_lead().await;
        let cap = if caller_is_lead {
            SandboxLevel::WorkspaceWrite
        } else {
            caller.config.as_ref().map(|c| c.sandbox).unwrap_or(SandboxLevel::WorkspaceWrite)
        };
        match requested_sandbox {
            Some(level) if sandbox_rank(level) > sandbox_rank(cap) => anyhow::bail!(
                "sandbox {} is more permissive than this chat's ({}); a child chat \
                 can never have a wider sandbox than its parent (only a Lead's \
                 workers may exceed their read-only parent, up to workspace-write)",
                sandbox_name(level),
                sandbox_name(cap)
            ),
            Some(level) => Ok(level),
            None => Ok(std::cmp::min_by_key(SandboxLevel::WorkspaceWrite, cap, |l| sandbox_rank(*l))),
        }
    }

    /// Whether the calling agent is a Lead (its engine says so on the item read).
    async fn caller_is_lead(&self) -> bool {
        self.mast
            .agent_tool(agent_tool_names::READ_CURRENT, json!({}))
            .await
            .ok()
            .and_then(|current| current.get("callerIsLead").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    async fn create_chat(
        &self,
        origin: Option<&AgentOrigin>,
        args: CreateChatArgs,
    ) -> anyhow::Result<Value> {
        // Agent mode: the ids derive from (token Chat, key), so a retry
        // finds the Chat it already created instead of minting another.
        let agent_key = match origin {
            Some(_) => Some(
                agent_tools::validate_idempotency_key(args.idempotency_key.as_deref())
                    .map_err(anyhow::Error::msg)?
                    .to_owned(),
            ),
            None => None,
        };
        let harnesses = self.mast.harnesses().await?;
        let harness = match args.harness.as_deref() {
            Some(raw) => {
                let id: HarnessId = parse_enum("harness", raw).map_err(anyhow::Error::msg)?;
                if let Some(info) = harnesses.iter().find(|h| h.id == id)
                    && !info.available()
                {
                    anyhow::bail!(
                        "harness {raw} is not available on this device (see list_harnesses)"
                    );
                }
                id
            }
            None => default_harness(&harnesses)?,
        };
        let catalog = if args.context_window.is_some()
            || args.model.as_deref().is_some_and(|m| !m.trim().is_empty())
        {
            Some(self.mast.models(harness).await)
        } else {
            None
        };
        if let Some(model) = args.model.as_deref().filter(|m| !m.trim().is_empty())
            && let Some(Ok(models)) = &catalog
            && !models.is_empty()
            && !models.iter().any(|m| m.id == model)
        {
            anyhow::bail!(
                "model {model:?} is not offered by {harness:?}; available: {}",
                models
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let reasoning: Option<ReasoningLevel> = match args.reasoning.as_deref() {
            Some(raw) => Some(parse_enum("reasoning level", raw).map_err(anyhow::Error::msg)?),
            None => None,
        };
        let requested_sandbox: Option<SandboxLevel> = match args.sandbox.as_deref() {
            Some(raw) => Some(parse_enum("sandbox", raw).map_err(anyhow::Error::msg)?),
            None => None,
        };
        // Agent mode: the calling Chat (its sandbox caps the child's, its cwd
        // bounds the child's cwd).
        let caller = match origin {
            Some(origin) => Some(
                self.mast
                    .chats()
                    .await?
                    .into_iter()
                    .find(|c| c.id == origin.chat_id)
                    .ok_or_else(|| anyhow::anyhow!("this agent's chat no longer exists"))?,
            ),
            None => None,
        };
        let sandbox = Box::pin(self.child_sandbox(origin.is_some(), caller.as_ref(), requested_sandbox)).await?;
        // A Space Manager reads and organises; it never changes files. Its
        // workers inherit that: read-only, never Auto, never a role chat, and
        // never reused (a reused chat would keep its own, wider sandbox).
        let space_manager = origin.is_some_and(|origin| origin.space_manager_space_id.is_some());
        if space_manager {
            if args.auto_approve == Some(true) {
                anyhow::bail!("autoApprove refused: a Space Manager's workers run read-only and on Ask");
            }
            if requested_sandbox.is_some_and(|level| level != SandboxLevel::ReadOnly) {
                anyhow::bail!("sandbox refused: a Space Manager's workers run read-only; omit sandbox or request read-only");
            }
            if args.standing_role.as_deref().map(str::trim).is_some_and(|role| !role.is_empty()) {
                anyhow::bail!("standingRole refused: a Space Manager does not start Leads, Managers or Coordinators; the user sets a project's coordination");
            }
        }
        let sandbox = if space_manager { SandboxLevel::ReadOnly } else { sandbox };
        // Auto (full access, never asks) is never wider than the parent: only
        // a chat that is itself on Auto may start an Auto child.
        let auto_approve = args.auto_approve.unwrap_or(false);
        if auto_approve
            && let Some(caller) = &caller
            && !caller.config.as_ref().is_some_and(|c| c.auto_approve)
        {
            anyhow::bail!(
                "autoApprove refused: a child chat can only be Auto when the calling chat is \
                 on Auto (never wider than its parent); set this chat's approval to Auto, or \
                 omit autoApprove to start the child on Ask"
            );
        }
        let lead_requested = matches!(args.standing_role.as_deref().map(str::trim), Some("lead" | "coordinator" | "manager"));
        let may_reuse = !args.new_chat && !lead_requested && !space_manager
            && args.work_item_id.as_deref().is_some_and(|item| !item.trim().is_empty());
        // An item worker can reuse a live chat or continue a stopped one with
        // its stored configuration. The engine checks the sandbox on a fresh
        // item launch if neither path applies.
        if !may_reuse && auto_approve && requested_sandbox.is_none()
            && sandbox == SandboxLevel::ReadOnly && !lead_requested
        {
            anyhow::bail!(
                "autoApprove refused: the child would inherit this chat's read-only sandbox. \
                 Request sandbox read-only explicitly for a read-only child, or omit autoApprove to reuse or continue the item's existing worker"
            );
        }
        // Preflight a pinned harness before claiming the operation or creating
        // an item for the worker. For item launches the engine also checks
        // the final harness, which a role default or quota failover can change.
        let launch_sandbox = if lead_requested { SandboxLevel::ReadOnly } else { sandbox };
        if launch_sandbox == SandboxLevel::ReadOnly
            && !may_reuse
            && args.harness.is_some()
            && !mast_harness::capabilities(harness).read_only
        {
            anyhow::bail!(
                "sandbox refused: {harness:?} cannot enforce read-only; choose Claude Code or Codex"
            );
        }
        // Never leave the model empty: the harness CLI would fall back to its
        // own default (e.g. `~/.claude/settings.json`), not the composer's.
        let mut model = mast_proto::resolve_model(harness, args.model.as_deref());
        if args.model.as_deref().is_none_or(|m| m.trim().is_empty()) {
            tracing::debug!(?harness, model = ?model, "create_chat had no model; filled in the Mast default");
        }
        let model_options = context_window_options(
            args.context_window.as_ref(), harness, model.as_ref(), catalog.as_ref(),
        )?;
        let config = ChatConfig {
            approval_rules: false,
            harness,
            model: model.clone(),
            reasoning,
            model_options,
            sandbox,
            // Ask unless requested, and then only under an Auto parent
            // (checked above; the engine re-checks it).
            auto_approve,
        };

        if let Some(peer) = args.peer.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            // A Lead on a paired device: this engine (the Manager's) admits it
            // against the whole project, then asks the device to create it.
            if self.mast.is_peer() {
                anyhow::bail!("peer is for a Manager's own server; a paired device cannot start a Lead");
            }
            let (Some(_origin), Some(key)) = (origin, agent_key.as_deref()) else {
                anyhow::bail!("peer is only available inside a Mast chat");
            };
            if args.standing_role.as_deref().map(str::trim) != Some("lead") {
                anyhow::bail!("peer is only for standingRole lead");
            }
            let item = args.work_item_id.as_deref().map(str::trim).filter(|i| !i.is_empty())
                .ok_or_else(|| anyhow::anyhow!("a Lead needs a workItemId"))?;
            let space = args.peer_project.as_deref().map(str::trim).filter(|p| !p.is_empty())
                .ok_or_else(|| anyhow::anyhow!("a Lead on a paired device needs peerProject (its Space id there)"))?;
            let reply = self
                .mast
                .agent_tool(
                    agent_tool_names::LAUNCH_PEER_LEAD,
                    json!({ "idempotencyKey": key, "workItemId": item, "peer": peer, "spaceId": space, "config": config }),
                )
                .await?;
            let mut reply = reply;
            reply["note"] = json!(
                "The Lead exists on the paired device but has no task yet: send its first prompt with the paired device's send_message (it is read-only and reports a bounded digest to you)."
            );
            return Ok(reply);
        }
        let (space, device_id) = match (origin, args.project.as_deref()) {
            // The personal assistant: any Space (on that Space's device), or
            // no Space on any device.
            (Some(origin), Some(project)) if origin.personal_assistant => {
                let space = self.mast.resolve_space(project).await?;
                if let Some(device) = args.device.as_deref()
                    && self.mast.resolve_device_id(Some(device)).await? != space.device_id
                {
                    anyhow::bail!(
                        "that Space is on another device; omit device or name the Space's own"
                    );
                }
                let device_id = space.device_id.clone();
                (Some(space), device_id)
            }
            // A Mast Manager with no Space of its own defaults to no Space
            // on its own device.
            (Some(origin), None)
                if origin.personal_assistant && (args.device.is_some() || origin.space_id.is_empty()) =>
            (
                None,
                self.mast.resolve_device_id(args.device.as_deref()).await?,
            ),
            // Agent mode: the token's Space on the token's device, only.
            (Some(origin), project) => {
                let space = self
                    .mast
                    .resolve_space(project.unwrap_or(&origin.space_id))
                    .await?;
                if space.id != origin.space_id {
                    anyhow::bail!(
                        "agents can only create chats in their own Space ({})",
                        short(&origin.space_id)
                    );
                }
                if let Some(device) = args.device.as_deref()
                    && self.mast.resolve_device_id(Some(device)).await? != origin.device_id
                {
                    anyhow::bail!("agents can only create chats on their own device");
                }
                if space.device_id != origin.device_id {
                    anyhow::bail!("agents can only create chats on their own device");
                }
                (Some(space), origin.device_id.clone())
            }
            (None, Some(project)) => {
                let space = self.mast.resolve_space(project).await?;
                let device_id = space.device_id.clone();
                (Some(space), device_id)
            }
            (None, None) => (
                None,
                self.mast.resolve_device_id(args.device.as_deref()).await?,
            ),
        };
        let cwd = args
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        if let (Some(caller), Some(cwd)) = (&caller, &cwd) {
            let roots = [
                space.as_ref().map(|s| s.path.as_str()),
                caller.cwd.as_deref(),
            ];
            if !path_within_any(cwd, &roots) {
                anyhow::bail!(
                    "agents can only start a child chat inside this Space's folder or \
                     this chat's working directory (cwd {cwd:?} is outside both)"
                );
            }
        }

        let mut work_item_id = args
            .work_item_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        // A chat inside a project with a worker destination that starts a
        // worker without `workItemId` gets a NEW item under the destination
        // (titled from the chat title or the prompt) instead of inheriting
        // its own item and nesting under it. Only when it could start for an
        // item anyway (a prompt, no cwd or branch).
        if work_item_id.is_none()
            && let Some(origin) = origin
            // Only in the caller's own Space: its destination is there.
            && space.as_ref().is_some_and(|s| s.id == origin.space_id)
            && cwd.is_none()
            && args.branch.as_deref().is_none_or(|b| b.trim().is_empty())
            && let Some(key) = agent_key.as_deref()
            && let Some(prompt) = args.prompt.as_deref().filter(|p| !p.trim().is_empty())
        {
            let current = self
                .mast
                .agent_tool(agent_tool_names::READ_CURRENT, json!({}))
                .await?;
            if let Some(destination) = current.get("workerDestinationId").and_then(Value::as_str) {
                let title: String = args
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .or_else(|| prompt.lines().map(str::trim).find(|l| !l.is_empty()))
                    .unwrap_or("Worker")
                    .chars()
                    .take(80)
                    .collect();
                let created = self
                    .mast
                    .agent_tool(
                        agent_tool_names::CREATE_CHILD,
                        json!({
                            "title": title,
                            "parentWorkItemId": destination,
                            "readOnlyWorker": (launch_sandbox == SandboxLevel::ReadOnly).then(|| json!({
                                "harness": harness,
                                "useManagerDefault": args.harness.is_none()
                                    && args.model.as_deref().is_none_or(|model| model.trim().is_empty()),
                            })),
                            "idempotencyKey": format!(
                                "wd-{}",
                                mast_proto::derive_id(key, "mcp-create-chat-item")
                            ),
                        }),
                    )
                    .await?;
                work_item_id = created
                    .get("workItemId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        if work_item_id.is_some() {
            if origin.is_none() {
                anyhow::bail!("workItemId is only available inside a Mast chat");
            }
            if cwd.is_some() || args.branch.as_deref().is_some_and(|b| !b.trim().is_empty()) {
                anyhow::bail!(
                    "cwd and branch cannot be set with workItemId: the child runs where the \
                     work item's execution setup says"
                );
            }
        }

        // Parent: the explicit `parent` argument, else the chat this server
        // speaks for. Resolved so a prefix/title works and a typo fails loud.
        // An agent may only record its own Chat (a child inherits the
        // parent's work item and instructions, so another parent would
        // reach into someone else's work).
        let explicit_parent = match args
            .parent
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            // A paired device's server: the parent is a chat on the caller's
            // own machine, which this engine cannot look up. The device keeps
            // it as an opaque id and hands the worker's reports back to the
            // caller's engine.
            Some(key) if self.mast.is_peer() => Some(key.to_owned()),
            Some(key) => Some(self.mast.resolve_chat(key).await?.id),
            None => None,
        };
        let parent_chat_id = match (origin, explicit_parent) {
            (Some(origin), Some(parent)) if parent != origin.chat_id => {
                anyhow::bail!("agents can only create child chats of their own chat; omit parent")
            }
            (Some(origin), _) => Some(origin.chat_id.clone()),
            (None, parent) => parent,
        };

        // Only a harness or model the caller named is a pin; an omitted one
        // leaves reuse as it was.
        let pins = ReusePins {
            harness: args.harness.as_deref().map(str::trim).filter(|h| !h.is_empty()).map(|_| harness),
            model: args.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned),
            account_id: args.account_id.as_deref().map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned),
        };
        // `lead` is true for any standing role the child starts in; the name says which.
        let standing_name: Option<&'static str> = match args.standing_role.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            None => None,
            Some("lead") if work_item_id.is_some() => Some("lead"),
            Some("coordinator") if work_item_id.is_some() => Some("coordinator"),
            Some("manager") if work_item_id.is_some() => Some("manager"),
            Some(role @ ("lead" | "coordinator" | "manager")) => anyhow::bail!("standingRole {role} needs a workItemId"),
            Some(other) => anyhow::bail!("standingRole must be \"lead\", \"coordinator\" or \"manager\", not {other:?}"),
        };
        let lead = standing_name.is_some();
        let review_role: Option<&'static str> = match args.role.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            None => None,
            Some("verifier" | "reviewer") if lead => anyhow::bail!("role cannot be combined with standingRole"),
            Some("verifier") if work_item_id.is_some() => Some("verifier"),
            Some("reviewer") if work_item_id.is_some() => Some("reviewer"),
            Some("verifier" | "reviewer") => anyhow::bail!("role needs a workItemId"),
            Some(other) => anyhow::bail!("role must be \"verifier\" or \"reviewer\", not {other:?}"),
        };
        let review = review_role.is_some();
        let candidate = if !args.new_chat && !lead && !review && let (Some(origin), Some(item)) = (origin, work_item_id.as_deref()) {
            Box::pin(self.reusable_chat(origin, item, &harnesses, &pins)).await?
        } else { None };

        // An account is honoured only by a work item's launch or reuse; a plain
        // chat would silently run on the default login.
        if pins.account_id.is_some() && work_item_id.is_none() {
            anyhow::bail!("accountId needs a workItemId: only a work item's chat can run on a named account");
        }
        if work_item_id.is_some() && candidate.is_none()
            && args.prompt.as_deref().is_none_or(|p| p.trim().is_empty())
        {
            anyhow::bail!("workItemId needs a prompt when starting a new chat");
        }
        if work_item_id.is_none() && launch_sandbox == SandboxLevel::ReadOnly
            && !mast_harness::capabilities(harness).read_only
        {
            anyhow::bail!(
                "sandbox refused: {harness:?} cannot enforce read-only; choose Claude Code or Codex"
            );
        }

        let (chat_id, replayed) = match (origin, agent_key.as_deref()) {
            (Some(origin), Some(key)) => {
                // Bind the key to these inputs first: a retry that changed its
                // request is a conflict, never the old chat returned silently.
                let inputs = json!({
                    "spaceId": space.as_ref().map(|s| &s.id),
                    "deviceId": device_id,
                    "config": config,
                    "parentChatId": parent_chat_id,
                    "title": args.title.as_deref().map(str::trim),
                    "branch": args.branch.as_deref().map(str::trim),
                    "cwd": cwd,
                    "prompt": args.prompt,
                });
                let mut inputs = inputs;
                if let Some(account) = &pins.account_id {
                    // Only when named, so keys claimed before it existed still replay.
                    inputs["accountId"] = json!(account);
                }
                if let Some(item) = &work_item_id {
                    // Only when set, so keys claimed before `workItemId`
                    // existed still replay.
                    inputs["workItemId"] = json!(item);
                }
                if args.new_chat { inputs["newChat"] = json!(true); }
                if let Some(name) = standing_name { inputs["standingRole"] = json!(name); }
                if let Some(role) = review_role { inputs["role"] = json!(role); }
                let mut legacy_inputs_hash = None;
                if work_item_id.is_some() && !args.new_chat && !lead {
                    // Old reuse hashes conflated omitted and explicit false, so
                    // a new request binds its posture. The engine still replays
                    // a key claimed under the old hash, which is already accepted.
                    legacy_inputs_hash = Some(mast_proto::derive_id(&inputs.to_string(), "mcp-create-chat-inputs"));
                    inputs["reusePostureVersion"] = json!(1);
                    if let Some(sandbox) = requested_sandbox {
                        inputs["requestedSandbox"] = json!(sandbox);
                    }
                    if let Some(auto) = args.auto_approve {
                        inputs["requestedAutoApprove"] = json!(auto);
                    }
                }
                let inputs_hash =
                    mast_proto::derive_id(&inputs.to_string(), "mcp-create-chat-inputs");
                let claim = self.mast
                    .agent_tool(
                        agent_tool_names::CLAIM_CHILD_CHAT,
                        json!({ "idempotencyKey": key, "inputsHash": inputs_hash,
                            "reuseChatId": candidate.as_ref().map(|c| &c.0.id),
                            "deliveryMode": candidate.as_ref().map(|c| &c.1),
                            "harness": harness, "accountId": pins.account_id,
                            "requestedSandbox": requested_sandbox,
                            "requestedAutoApprove": args.auto_approve,
                            "legacyInputsHash": legacy_inputs_hash,
                            // The engine refuses a Mast Manager's first turn in
                            // another Space before any chat is created.
                            "spaceId": space.as_ref().map(|s| &s.id),
                            "firstTurn": args.prompt.as_deref().is_some_and(|p| !p.trim().is_empty()) }),
                    )
                    .await?;
                let operation_id = agent_tools::operation_id(&origin.chat_id, key);
                if claim["reuseChatId"].is_string() {
                    return Box::pin(self.reuse_chat(origin, &claim, work_item_id.as_deref(), &args, operation_id)).await;
                }
                let chat_id = mast_proto::derive_id(&operation_id, mast_proto::roles::CHAT);
                let existing = self
                    .mast
                    .chats()
                    .await?
                    .into_iter()
                    .find(|c| c.id == chat_id);
                if let Some(existing) = &existing
                    && existing.parent_chat_id.as_deref() != Some(origin.chat_id.as_str())
                {
                    anyhow::bail!("idempotency_key names a chat this chat did not create");
                }
                if let Some(existing) = &existing {
                    check_existing_posture(existing, &args)?;
                }
                (chat_id, existing.is_some())
            }
            _ => (uuid::Uuid::new_v4().to_string(), false),
        };
        if work_item_id.is_some() && args.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
            anyhow::bail!("workItemId needs a prompt when starting a new chat");
        }
        // For a work item the engine starts the child through the launch
        // workflow (Chat, assignment, execution binding, effective
        // instructions, first Turn), after checking the item is the
        // caller's or a descendant; ids derive from the same
        // (caller, key) operation, so retries replay.
        let launched = match (&work_item_id, agent_key.as_deref(), &args.prompt) {
            (Some(item), Some(key), Some(prompt)) => {
                // The engine fills an unnamed model from the role default
                // (`modelOmitted` below), even when a window was checked
                // against the local default model here.
                let mut launch_config = config.clone();
                if args.model.as_deref().is_none_or(|m| m.trim().is_empty())
                    && launch_config.model_options.is_empty()
                {
                    launch_config.model = None;
                    model = None;
                }
                let reply = self
                    .mast
                    .agent_tool(
                        agent_tool_names::LAUNCH_CHILD_CHAT,
                        json!({
                            "idempotencyKey": key,
                            "workItemId": item,
                            "prompt": prompt,
                            "config": launch_config,
                            // The config above may be filled in; these say
                            // whether the caller chose, so a Manager's worker
                            // default can tell omitted from explicit.
                            "harnessOmitted": args.harness.as_deref().is_none_or(|h| h.trim().is_empty()),
                            "modelOmitted": args.model.as_deref().is_none_or(|m| m.trim().is_empty()),
                            // A new chat the caller forced is a separate (reviewer or
                            // parallel) assignment; otherwise the engine continues the
                            // item's existing worker as a hand-off.
                            "separate": args.new_chat || lead || review,
                            "standingRole": standing_name,
                            "launchRole": review_role,
                            "sandboxRequested": requested_sandbox.is_some(),
                            "autoApproveRequested": args.auto_approve.is_some(),
                            // The engine authorizes it against this chat's own pin.
                            "accountId": pins.account_id,
                        }),
                    )
                    .await?;
                if reply.get("chatId").and_then(Value::as_str) != Some(chat_id.as_str()) {
                    anyhow::bail!("the engine started an unexpected chat for this request");
                }
                Some(reply)
            }
            _ => None,
        };
        let requested_harness = harness;
        let requested_model = args.model.as_deref().map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned);
        let requested_reasoning = args.reasoning.as_deref().is_some_and(|r| !r.trim().is_empty()).then_some(reasoning).flatten();
        // The engine may have resolved a different harness or model than the
        // local defaults above (a Manager's worker default): report and keep
        // what the chat actually runs on.
        let (harness, model, reasoning, config) = match launched
            .as_ref()
            .and_then(|r| r.get("config"))
            .and_then(|c| serde_json::from_value::<ChatConfig>(c.clone()).ok())
        {
            Some(resolved) => (
                resolved.harness,
                resolved.model.clone(),
                resolved.reasoning,
                resolved,
            ),
            None => (harness, model, reasoning, config),
        };
        let cwd = match launched
            .as_ref()
            .and_then(|r| r.get("executionRoot"))
            .and_then(Value::as_str)
        {
            Some(root) => Some(root.to_owned()),
            None => cwd,
        };
        if launched.is_none() {
            let mut mutate = json!({
                "op": "createChat",
                "chatId": chat_id,
                "deviceId": device_id,
                "config": config,
            });
            if let Some(space) = &space {
                mutate["spaceId"] = json!(space.id);
            }
            if let Some(parent) = &parent_chat_id {
                mutate["parentChatId"] = json!(parent);
            }
            if let Some(branch) = args
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
            {
                mutate["branch"] = json!(branch);
            }
            if let Some(cwd) = &cwd {
                mutate["cwd"] = json!(cwd);
            }
            // `createChat` is a no-op for an existing row (never a retarget).
            self.mast.mutate(mutate).await?;
        }
        // A replay leaves the title alone (the user may have renamed it).
        if let Some(title) = args
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !replayed)
        {
            self.mast
                .mutate(json!({ "op": "renameChat", "chatId": chat_id, "title": title }))
                .await?;
        }

        let mut result = json!({
            "chatId": chat_id,
            "url": mast_proto::session_link::session_link(&chat_id),
            "deviceId": device_id,
            "project": space.as_ref().map(|s| json!({ "id": s.id, "name": s.display_name(), "path": s.path })),
            "harness": harness,
            "model": model,
            "reasoning": reasoning,
            "title": args.title,
            "parentChatId": parent_chat_id,
            "replayed": replayed,
        });
        add_failover_report(&mut result, requested_harness, requested_model, requested_reasoning, launched.as_ref());
        if let Some(item) = &work_item_id {
            result["workItemId"] = json!(item);
            result["executionRoot"] = json!(cwd);
        }
        if let Some(prompt) = args.prompt.filter(|p| !p.trim().is_empty()) {
            // The row may not have folded into WatchChats yet; build the
            // chat locally from what we just wrote rather than re-reading.
            let chat = Chat {
                id: chat_id.clone(),
                device_id: device_id.clone(),
                title: args.title.clone(),
                archived: false,
                cwd: cwd.clone(),
                branch: args.branch.clone(),
                checkout_id: None,
                source_context: None,
                config: Some(config),
                last_message_preview: None,
                last_message_at: None,
                created_at: chrono::Utc::now(),
                harness_session_id: None,
                harness_session_cwd: None,
                actual_model: None,
                scheduled_task: None,
                scheduled_task_info: None,
                standing_role_successor: None,
                launch_role: None,
                hand_off_from: None,
                parent_chat_id: parent_chat_id.clone(),
                side_of: None,
                followup_of: None,
                side_absorbed_through: None,
                space_id: space.as_ref().map(|s| s.id.clone()),
                last_seen_at: None,
                room_gen: None,
                linked_pr_url: None,
                linked_pr_source: None,
                linked_ticket_id: None,
                linked_ticket_source: None,
            };
            let sent = match agent_key.as_deref() {
                // The launch already queued the first Turn.
                Some(_) if launched.is_some() => {
                    let launch = launched.as_ref();
                    json!({
                        "delivery": "run",
                        "id": launch.and_then(|r| r.get("commandId")).cloned().unwrap_or(Value::Null),
                        "state": launch.and_then(|r| r.get("state")).cloned().unwrap_or(Value::Null),
                        "detail": launch.and_then(|r| r.get("detail")).cloned().unwrap_or(Value::Null),
                        "chatStatusAtSend": "idle",
                    })
                }
                // The engine derives the message and command ids from the
                // key, queues at most one first Turn per key, and builds the
                // Run from the child's stored config (only the prompt is ours).
                Some(key) => {
                    let queued = self
                        .mast
                        .agent_tool(
                            agent_tool_names::QUEUE_CHILD_CHAT_TURN,
                            json!({
                                "chatId": chat.id,
                                "idempotencyKey": key,
                                "prompt": prompt,
                            }),
                        )
                        .await?;
                    json!({
                        "delivery": "run",
                        "id": queued.get("commandId").cloned().unwrap_or(Value::Null),
                        "queued": queued.get("queued").cloned().unwrap_or(Value::Null),
                        "chatStatusAtSend": "idle",
                    })
                }
                None => {
                    self.deliver(&chat, space.as_ref(), &harnesses, None, prompt, "run", DeliveryTrail::default())
                        .await?
                }
            };
            result["sent"] = sent;
            if args.wait {
                result["turn"] = self
                    .await_turn(&chat, None, args.timeout_secs, Some(now_millis()))
                    .await?;
            }
        }
        Ok(result)
    }

    async fn read_chat(
        &self,
        origin: Option<&AgentOrigin>,
        args: ReadChatArgs,
    ) -> anyhow::Result<Value> {
        let mut args = args;
        let chat = self
            .reach_chat(origin, &args.chat, Reach::ReadScope)
            .await?;
        // A leaf worker (never a Manager, Lead, Verifier or Admin) reads its
        // own chat, parent and children, and a short window of its recorded
        // handoff predecessor; a sibling is refused.
        if let Some(origin) =
            origin.filter(|o| o.catalog_role == Some(mast_proto::AgentRoleProfile::Worker))
        {
            args.limit = self.fence_worker_read(origin, &chat, args.limit).await?;
        }
        let entries = self.mast.transcript(&chat.id).await?;
        let rendered = render_entries(
            &entries,
            RenderOptions {
                include_reasoning: args.include_reasoning,
                include_tools: args.include_tools.unwrap_or(true),
            },
        );
        let total = rendered.len();
        let limit = args.limit.unwrap_or(DEFAULT_READ_CHAT_LIMIT).clamp(1, 500);
        let end = total.saturating_sub(args.offset);
        let start = end.saturating_sub(limit);
        let (window, dropped) = cap_messages(
            rendered[start..end].to_vec(),
            MAX_MESSAGE_BYTES,
            MAX_RESULT_BYTES,
        );
        let start = start + dropped;
        let truncated = dropped > 0 || window.iter().any(|m| m.text_omitted_bytes.is_some());
        let mut result = json!({
            "chatId": chat.id,
            "url": mast_proto::session_link::session_link(&chat.id),
            "title": chat.title,
            "total": total,
            "returned": window.len(),
            "olderRemaining": start,
            "newerSkipped": total - end,
            "pendingInput": last_pending_input(&rendered),
            "messages": window,
        });
        if truncated {
            result["truncated"] = json!(true);
        }
        if start > 0 || truncated {
            result["nextOffset"] = json!(total - start);
        }
        Ok(result)
    }

    /// The `limit` a leaf worker may use to read `target`, or the refusal.
    async fn fence_worker_read(
        &self,
        origin: &AgentOrigin,
        target: &Chat,
        limit: Option<usize>,
    ) -> anyhow::Result<Option<usize>> {
        use mast_proto::context_slice::{ReadChatFacts, classify_chat, worker_read_chat_window};

        let caller_parent = self
            .mast
            .chats()
            .await?
            .into_iter()
            .find(|c| c.id == origin.chat_id)
            .and_then(|c| c.parent_chat_id);
        let predecessors: Vec<String> = self
            .project_scope()
            .await
            .and_then(|v| serde_json::from_value(v["handoffSourceChatIds"].clone()).ok())
            .unwrap_or_default();
        let relation = classify_chat(&ReadChatFacts {
            caller_chat_id: &origin.chat_id,
            caller_parent_id: caller_parent.as_deref(),
            target_chat_id: &target.id,
            target_parent_id: target.parent_chat_id.as_deref(),
            recorded_predecessors: &predecessors,
        });
        worker_read_chat_window(relation, limit).map_err(anyhow::Error::from)
    }

    async fn send_message(
        &self,
        origin: Option<&AgentOrigin>,
        args: SendArgs,
    ) -> anyhow::Result<Value> {
        let text = args.text.trim();
        if text.is_empty() {
            anyhow::bail!("text is empty");
        }
        let chat = self
            .reach_chat(origin, &args.chat, Reach::MessageScope)
            .await?;
        if origin.is_some_and(|o| o.chat_id == chat.id) {
            anyhow::bail!(
                "refusing to send a message to your own chat ({})",
                short(&chat.id)
            );
        }
        // The Mast Manager messages only role holders in another Space; the
        // engine decides on the live designation. This is an early, clearer
        // refusal only: delivery is checked again engine-side, so a reply
        // without a verdict lets the send through to that check.
        if origin.is_some_and(|o| o.personal_assistant) {
            let reply = self
                .mast
                .agent_tool(agent_tool_names::PROJECT_SCOPE_CHATS, json!({ "mastManagerMessageTo": chat.id }))
                .await?;
            if reply["allowed"] == false {
                let reason = reply["reason"].as_str().unwrap_or("refused: the Mast Manager may not message this chat");
                anyhow::bail!("{reason}");
            }
        }
        let caller = match origin {
            Some(origin) => Some(
                self.mast
                    .chats()
                    .await?
                    .into_iter()
                    .find(|c| c.id == origin.chat_id)
                    .ok_or_else(|| anyhow::anyhow!("this agent's chat no longer exists"))?,
            ),
            None => None,
        };
        let caller_parent = caller.as_ref().and_then(|c| c.parent_chat_id.clone());
        if let Some(origin) = origin
            && chat.parent_chat_id.as_deref() != Some(origin.chat_id.as_str())
            && caller_parent.as_deref() != Some(chat.id.as_str())
        {
            let caller = caller.as_ref().expect("agent caller was resolved");
            let caller_sandbox = caller
                .config
                .as_ref()
                .map(|c| c.sandbox)
                .unwrap_or(SandboxLevel::WorkspaceWrite);
            let target_sandbox = chat
                .config
                .as_ref()
                .map(|c| c.sandbox)
                .unwrap_or(SandboxLevel::WorkspaceWrite);
            if sandbox_rank(target_sandbox) > sandbox_rank(caller_sandbox) {
                anyhow::bail!(
                    "target chat sandbox {} is more permissive than your sandbox {}; messaging it is refused",
                    sandbox_name(target_sandbox),
                    sandbox_name(caller_sandbox)
                );
            }
            if chat.config.as_ref().is_some_and(|c| c.auto_approve)
                && !caller.config.as_ref().is_some_and(|c| c.auto_approve)
            {
                let plain_note = !args.wait && args.operation_id.is_none()
                    && matches!(args.mode.as_deref(), None | Some("auto" | "queue"));
                let same_project = plain_note
                    && caller.space_id.is_some()
                    && caller.space_id == chat.space_id
                    && self.mast.agent_tool(
                        agent_tool_names::PROJECT_SCOPE_CHATS,
                        json!({ "sameProjectAsChatId": chat.id }),
                    ).await.is_ok_and(|reply| reply["sameProject"] == true);
                if !same_project {
                    anyhow::bail!(
                        "target chat uses auto-approval but your chat does not; only plain notes \
                         within the same project can cross this approval boundary. Use report_to_parent for a parent report."
                    );
                }
            }
        }
        if let Some(origin) = origin
            && chat.parent_chat_id.as_deref() != Some(origin.chat_id.as_str())
            && caller_parent.as_deref() == Some(chat.id.as_str())
        {
            anyhow::bail!(
                "use `report_to_parent` instead of `send_message` to message your parent chat ({}); \
                 `report_to_parent` queues your update for the parent and supports `completion` and `finalHandback`",
                short(&chat.id)
            );
        }
        let (spaces, sessions, harnesses) = tokio::try_join!(
            self.mast.spaces(),
            self.mast.sessions(),
            self.mast.harnesses()
        )?;
        let space = chat
            .space_id
            .as_deref()
            .and_then(|id| spaces.iter().find(|s| s.id == id));
        let baseline = session_for(&sessions, &chat);
        // An agent's plain note must not redirect a running worker: it waits
        // for the turn to end unless the agent asks to steer. A send that
        // waits for the reply is a question, not a note: it keeps the
        // composer's delivery, because a queued row would be answered after
        // the running turn that `wait` returns at.
        let mut operation_id = args.operation_id.clone();
        let mode = if args.hold_until_work {
            // A hold is an instruction, not a question or a redirect, and a
            // retry must find the row it already left: it needs the caller's
            // chat and a stable key.
            if args.wait || matches!(args.mode.as_deref(), Some("run" | "steer")) {
                anyhow::bail!("holdUntilWork cannot be combined with wait, run or steer");
            }
            let Some(origin) = origin else {
                anyhow::bail!("holdUntilWork is only available to agents Mast started in a chat");
            };
            let key = agent_tools::validate_idempotency_key(args.idempotency_key.as_deref())
                .map_err(anyhow::Error::msg)?;
            operation_id = Some(agent_tools::operation_id(&origin.chat_id, key));
            "held"
        } else {
            match args.mode.as_deref().unwrap_or("auto") {
                "agent_auto" => anyhow::bail!("unknown mode \"agent_auto\"; expected auto, run, steer, or queue"),
                "auto" if origin.is_some() && !args.wait => "agent_auto",
                mode => mode,
            }
        };
        let sent_at = now_millis();
        let body = self.attribute(origin, &chat, text).await;
        let mut result = json!({
            "chatId": chat.id,
            "title": chat.title,
        });
        result["sent"] = self
            .deliver(
                &chat, space, &harnesses, baseline.as_ref(), body, mode,
                DeliveryTrail { operation_id: operation_id.as_deref(), source: origin.map(|o| o.chat_id.as_str()) },
            )
            .await?;
        if args.wait {
            result["turn"] = self
                .await_turn(&chat, baseline.as_ref(), args.timeout_secs, Some(sent_at))
                .await?;
        }
        Ok(result)
    }

    async fn report_to_parent(
        &self,
        origin: Option<&AgentOrigin>,
        args: ReportArgs,
    ) -> anyhow::Result<Value> {
        let Some(origin) = origin else {
            anyhow::bail!("report_to_parent is only available to agents Mast started in a chat");
        };
        let text = args.text.trim();
        if text.is_empty() {
            anyhow::bail!("text is empty");
        }
        if let Some(handback) = args.final_handback {
            if args.completion.is_some() {
                anyhow::bail!(
                    "completion cannot be combined with finalHandback: report the tested commit first, then hand back"
                );
            }
            let sent = self.mast.agent_tool(agent_tool_names::FINAL_HANDBACK, json!({
                "expectedGeneration": handback.assignment_generation,
                "idempotencyKey": handback.idempotency_key,
                "keepChat": handback.keep_chat,
                "report": text,
            })).await?;
            return Ok(json!({ "parentChatId": sent["parentChatId"], "sent": sent }));
        }
        let me = self.mast.resolve_chat(&origin.chat_id).await?;
        // The engine decides: a worker a paired device started has no parent
        // chat here, yet its reports are kept for that device to collect.
        let sent = self.send_report(origin, text, args.completion.as_ref()).await?;
        let parent = me.parent_chat_id.clone().or_else(|| sent["parentChatId"].as_str().map(str::to_owned));
        Ok(json!({ "parentChatId": parent, "sent": sent }))
    }

    /// Queue `text` as a worker report to the caller's parent (engine side:
    /// the wake queue, same Space, parent's host device).
    async fn send_report(
        &self,
        origin: &AgentOrigin,
        text: &str,
        completion: Option<&mast_proto::ReportCompletion>,
    ) -> anyhow::Result<Value> {
        self.mast
            .call(
                methods::REPORT_TO_PARENT,
                json!({ "chatId": origin.chat_id, "text": text, "completion": completion }),
            )
            .await
    }

    async fn wait_for_turn(
        &self,
        origin: Option<&AgentOrigin>,
        args: WaitArgs,
    ) -> anyhow::Result<Value> {
        let chat = self
            .reach_chat(origin, &args.chat, Reach::CommunicationScope)
            .await?;
        let turn = self
            .await_turn(&chat, None, args.timeout_secs, None)
            .await?;
        Ok(json!({ "chatId": chat.id, "title": chat.title, "turn": turn }))
    }

    async fn archive_chat(
        &self,
        origin: Option<&AgentOrigin>,
        args: ArchiveArgs,
    ) -> anyhow::Result<Value> {
        let archived = args.archived.unwrap_or(true);
        if origin.is_some() {
            let chat = self
                .reach_chat(origin, &args.chat, Reach::ArchiveScope)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "agents can only archive chats they created and the workers in their \
                         project (admin chats: any chat of their Space): {e}"
                    )
                })?;
            return self
                .mast
                .agent_tool(
                    agent_tool_names::CHAT_ARCHIVE,
                    json!({
                        "chatId": chat.id, "archived": archived,
                        "force": args.force, "reason": args.reason,
                    }),
                )
                .await;
        }
        let chat = self.reach_chat(origin, &args.chat, Reach::Child).await?;
        self.mast
            .mutate(json!({ "op": "setChatArchived", "chatId": chat.id, "archived": archived }))
            .await?;
        Ok(json!({ "chatId": chat.id, "title": chat.title, "archived": archived }))
    }

    async fn interrupt_chat(
        &self,
        origin: Option<&AgentOrigin>,
        args: ChatArgs,
    ) -> anyhow::Result<Value> {
        let chat = self.reach_chat(origin, &args.chat, Reach::Child).await?;
        // The source lets the engine apply the Mast Manager's rule; a
        // non-Run command is queued the same either way.
        let command_id = self
            .mast
            .queue_command_from(&chat.id, &SessionCommandPayload::Interrupt {}, origin.map(|o| o.chat_id.as_str()))
            .await?;
        Ok(json!({ "chatId": chat.id, "commandId": command_id }))
    }

    async fn respond_to_input(
        &self,
        origin: Option<&AgentOrigin>,
        args: RespondArgs,
    ) -> anyhow::Result<Value> {
        let chat = self.reach_chat(origin, &args.chat, Reach::Child).await?;
        let entries = self.mast.transcript(&chat.id).await?;
        let rendered = render_entries(&entries, RenderOptions::default());
        let pending = last_pending_input(&rendered)
            .ok_or_else(|| anyhow::anyhow!("chat {} has no pending question", short(&chat.id)))?;
        let request_id = pending
            .get("requestId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("pending input has no request id"))?
            .to_owned();
        if args.request_id.as_ref().is_some_and(|id| id != &request_id) {
            anyhow::bail!("request id does not match pending request {request_id}");
        }
        let questions: Vec<mast_proto::UserInputQuestion> = serde_json::from_value(
            pending
                .get("questions")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("pending input has no questions"))?,
        )?;
        let mut answers: Vec<UserInputAnswer> = args
            .answers
            .into_iter()
            .map(|a| UserInputAnswer {
                question_id: a.question_id.unwrap_or_default(),
                labels: a.labels,
            })
            .collect();
        mast_proto::validate_input_answers(&questions, &mut answers).map_err(anyhow::Error::msg)?;
        // A saved permission rule is the user's decision, never an agent's.
        if answers.iter().any(|a| {
            a.labels
                .iter()
                .any(|l| mast_proto::is_always_allow_label(l))
        }) {
            anyhow::bail!("only the user can choose Always allow; answer Yes or No");
        }
        if let Some(origin) = origin {
            self.enforce_respond_approval_posture(origin, &chat, &questions, &answers)
                .await?;
        }
        let command_id = self
            .mast
            .queue_command_from(
                &chat.id,
                &SessionCommandPayload::RespondInput {
                    request_id: request_id.clone(),
                    answers,
                    origin: mast_proto::TurnOrigin::Agent,
                },
                origin.map(|o| o.chat_id.as_str()),
            )
            .await?;
        Ok(json!({ "chatId": chat.id, "requestId": request_id, "commandId": command_id }))
    }

    /// Enforce caller approval posture for agent `respond_to_input` calls.
    /// Agents may always answer `"No"`; approving (`"Yes"` or any non-`"No"`
    /// label) on an approval prompt requires caller `Auto`
    /// (`auto_approve && sandbox != ReadOnly`), or caller `Rules`
    /// (`approval_rules && sandbox != ReadOnly`) matching an enabled Space
    /// `ApprovalRule` on `question.command_approval`. Interactive UI approvals
    /// do not pass through MCP and remain untouched.
    async fn enforce_respond_approval_posture(
        &self,
        origin: &AgentOrigin,
        target: &Chat,
        questions: &[mast_proto::UserInputQuestion],
        answers: &[UserInputAnswer],
    ) -> anyhow::Result<()> {
        let approving: Vec<&mast_proto::UserInputQuestion> = answers
            .iter()
            .filter_map(|answer| {
                let question = questions.iter().find(|q| q.id == answer.question_id)?;
                if !is_approval_question(question) || is_denial_answer(answer) {
                    return None;
                }
                Some(question)
            })
            .collect();
        if approving.is_empty() {
            return Ok(());
        }
        let caller = self
            .mast
            .chats()
            .await?
            .into_iter()
            .find(|c| c.id == origin.chat_id)
            .ok_or_else(|| anyhow::anyhow!("this agent's chat no longer exists"))?;
        let caller_sandbox = caller
            .config
            .as_ref()
            .map(|c| c.sandbox)
            .unwrap_or(SandboxLevel::WorkspaceWrite);
        if caller_sandbox == SandboxLevel::ReadOnly {
            anyhow::bail!(
                "cannot approve a child's approval prompt from a read-only chat; answer No or let the user approve it"
            );
        }
        let caller_auto = caller.config.as_ref().is_some_and(|c| c.auto_approve);
        if caller_auto {
            return Ok(());
        }
        let caller_rules = caller.config.as_ref().is_some_and(|c| c.approval_rules);
        if !caller_rules {
            anyhow::bail!(
                "cannot approve a child's approval prompt from an Ask-mode chat (requires Auto, or Rules matching an enabled Space approval rule); answer No or let the user approve it"
            );
        }
        let Some(space_id) = target.space_id.as_deref().filter(|s| !s.is_empty()) else {
            anyhow::bail!(
                "cannot approve this prompt from a Rules-mode chat: target chat has no Space approval rules; answer No or let the user approve it"
            );
        };
        if target.device_id != origin.device_id {
            anyhow::bail!(
                "cannot approve a remote device's command prompt from a Rules-mode chat; answer No or let the user approve it"
            );
        }
        let spaces = self.mast.spaces().await?;
        let Some(space) = spaces
            .iter()
            .find(|s| s.id == space_id && s.device_id == origin.device_id)
        else {
            anyhow::bail!(
                "cannot approve this prompt from a Rules-mode chat: Space approval rules are unavailable on this device; answer No or let the user approve it"
            );
        };
        let outline_value = self
            .mast
            .snapshot(methods::WATCH_WORK_OUTLINE, json!({ "spaceId": space_id }))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "cannot approve this prompt from a Rules-mode chat: Space approval rules could not be read; answer No or let the user approve it"
                )
            })?;
        let snapshot: mast_proto::WorkOutlineSnapshot = serde_json::from_value(outline_value)
            .map_err(|_| {
                anyhow::anyhow!(
                    "cannot approve this prompt from a Rules-mode chat: Space approval rules could not be decoded; answer No or let the user approve it"
                )
            })?;
        let target_harness = target.config.as_ref().map(|c| c.harness);
        for question in approving {
            let Some(details) = question.command_approval.as_ref() else {
                anyhow::bail!(
                    "cannot approve a non-command approval prompt from a Rules-mode chat; answer No or let the user approve it"
                );
            };
            if !command_matches_space_approval_rules(
                details,
                target_harness,
                &space.path,
                &snapshot.space_settings.approval_rules,
            ) {
                anyhow::bail!(
                    "cannot approve this command from a Rules-mode chat: no enabled Space approval rule matches; answer No or let the user approve it"
                );
            }
        }
        Ok(())
    }

    // ---- shared pieces -------------------------------------------------------

    /// Verdicts for `chats` when this server speaks for a Chat (only the ones
    /// in its archive scope get one).
    async fn chat_archive_info(
        &self,
        origin: Option<&AgentOrigin>,
        chats: &[&Chat],
    ) -> std::collections::HashMap<String, Value> {
        if origin.is_none() || chats.is_empty() {
            return Default::default();
        }
        let ids: Vec<String> = chats.iter().map(|c| c.id.clone()).collect();
        self.archive_info(&ids).await.unwrap_or_default()
    }

    /// The engine's finished-worker verdicts (`archivable`, `reason`) for
    /// `ids`, or for every chat in the caller's archive scope when empty.
    async fn archive_info(
        &self,
        ids: &[String],
    ) -> Option<std::collections::HashMap<String, Value>> {
        let reply = self
            .mast
            .agent_tool(
                agent_tool_names::CHAT_ARCHIVE_INFO,
                json!({ "chatIds": ids }),
            )
            .await
            .ok()?;
        serde_json::from_value(reply["chats"].clone()).ok()
    }

    /// Resolve a chat key. Without a token: any chat. With one: only among
    /// the chats the token's Chat may reach (so a foreign chat is neither
    /// targeted nor revealed by an ambiguity error).
    async fn reach_chat(
        &self,
        origin: Option<&AgentOrigin>,
        key: &str,
        reach: Reach,
    ) -> anyhow::Result<Chat> {
        let Some(origin) = origin else {
            return self.mast.resolve_chat(key).await;
        };
        let allow_self = !matches!(
            reach,
            Reach::Child | Reach::ArchiveScope | Reach::CommunicationScope
        );
        // `whoami` names the caller's own chat, as the server instructions say.
        let key = if is_whoami(key) {
            if !allow_self || reach == Reach::MessageScope {
                anyhow::bail!("\"whoami\" is your own chat ({}); this tool cannot target it", origin.chat_id);
            }
            origin.chat_id.as_str()
        } else {
            key
        };
        // Admin chats reach their whole Space for everything but interrupt/respond.
        let admin_ok = reach != Reach::Child;
        let scope = self.reach_scope(origin, reach).await;
        // An exact id is the first rule of `resolve_chat_in`, so when the key
        // names a reachable chat the key's row and the caller's own (for its
        // parent) settle it without reading every chat.
        let ids: &[&str] = if key == origin.chat_id { &[key] } else { &[key, origin.chat_id.as_str()] };
        if let Ok(rows) = self.mast.chats_by_ids(ids).await
            && let Some(chat) = scope
                .filter(origin, reach, allow_self, admin_ok, rows)
                .into_iter()
                .find(|c| c.id == key)
        {
            return Ok(chat);
        }
        let all = self.mast.chats().await?;
        let chats = scope.filter(origin, reach, allow_self, admin_ok, all);
        if matches!(scope, ReachScope::Everything) {
            return resolve_chat_in(&chats, key);
        }
        resolve_chat_in(&chats, key).map_err(|_| {
            if let ReachScope::Manager { up, .. } = scope {
                return if up {
                    anyhow::anyhow!(
                        "no chat matches {key:?}: a project manager reaches only the chats of its own project, \
                         the Managers of the projects that enclose it, and its parent"
                    )
                } else {
                    anyhow::anyhow!("no chat matches {key:?}: a project manager reaches only the chats of its own project")
                };
            }
            if matches!(reach, Reach::CommunicationScope | Reach::MessageScope | Reach::ReadScope) {
                let extra = match reach { Reach::MessageScope => ", and your parent", Reach::ReadScope => ", and your own chat", _ => "" };
                return anyhow::anyhow!(
                    "no chat matches {key:?}: you can reach chats you created and non-archived chats on your item subtree or in your project{extra}"
                );
            }
            anyhow::anyhow!(
                "no chat this chat created{} matches {key:?}; agents can only reach the chats \
                 they created (list_chats shows them){}",
                if allow_self {
                    " (or this chat itself)"
                } else {
                    ""
                },
                if reach == Reach::ArchiveScope {
                    ", and archive the workers in their own project"
                } else {
                    ""
                }
            )
        })
    }

    /// What `reach_chat` needs from the engine besides the chat rows, read
    /// once per call.
    async fn reach_scope(&self, origin: &AgentOrigin, reach: Reach) -> ReachScope {
        if origin.personal_assistant {
            return ReachScope::Everything;
        }
        if origin.manager_scope_item_id.is_some() {
            let up = matches!(reach, Reach::MessageScope | Reach::ReadScope);
            let (managed, enclosing) = self.manager_reach(origin, up).await;
            return ReachScope::Manager { up, managed, enclosing };
        }
        let mut handoff_sources: Vec<String> = Vec::new();
        let project_chats: Vec<String> = if matches!(reach, Reach::CommunicationScope | Reach::MessageScope | Reach::ReadScope) {
            self.project_scope()
                .await
                .and_then(|v| {
                    handoff_sources = serde_json::from_value(v["handoffSourceChatIds"].clone()).unwrap_or_default();
                    serde_json::from_value(v["chatIds"].clone()).ok()
                })
                .unwrap_or_default()
        } else if reach == Reach::ArchiveScope {
            self.archive_info(&[])
                .await
                .map(|info| info.into_keys().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        ReachScope::Agent { project_chats, handoff_sources }
    }

    /// The chats of the project the caller manages right now, from the
    /// engine (empty for anyone else, and when the engine predates the
    /// grant). The engine re-derives it from the role record on every call.
    async fn manager_chat_ids(&self, origin: &AgentOrigin) -> Vec<String> {
        if origin.manager_scope_item_id.is_none() {
            return Vec::new();
        }
        self.project_scope()
            .await
            .and_then(|v| serde_json::from_value(v["managerChatIds"].clone()).ok())
            .unwrap_or_default()
    }

    /// [`Self::manager_chat_ids`] and, when `up`, the enclosing Managers and
    /// parent a manager may message and read (`enclosingManagerChatIds`), from
    /// one engine call.
    async fn manager_reach(&self, origin: &AgentOrigin, up: bool) -> (Vec<String>, Vec<String>) {
        if origin.manager_scope_item_id.is_none() {
            return (Vec::new(), Vec::new());
        }
        let Some(scope) = self.project_scope().await else {
            return (Vec::new(), Vec::new());
        };
        let ids = |field: &str| -> Vec<String> { serde_json::from_value(scope[field].clone()).unwrap_or_default() };
        let enclosing = if up { ids("enclosingManagerChatIds") } else { Vec::new() };
        (ids("managerChatIds"), enclosing)
    }

    /// The engine's project-scope reply, one call (`chatIds`,
    /// `handoffSourceChatIds`, and `managerChatIds` for a manager token).
    async fn project_scope(&self) -> Option<Value> {
        self.mast
            .agent_tool(agent_tool_names::PROJECT_SCOPE_CHATS, json!({}))
            .await
            .ok()
    }

    /// Prefix the sender's identity when this server speaks for a chat, so
    /// the receiving agent (and the human reading that transcript) can tell
    /// an agent-to-agent message from a typed one.
    async fn attribute(&self, origin: Option<&AgentOrigin>, target: &Chat, text: &str) -> String {
        let Some(origin_id) = origin.map(|o| o.chat_id.as_str()) else {
            return text.to_owned();
        };
        if origin_id == target.id {
            return text.to_owned();
        }
        let title = match self.mast.resolve_chat(origin_id).await {
            Ok(chat) => chat.title,
            Err(_) => None,
        };
        let label = match title {
            Some(title) if !title.trim().is_empty() => {
                format!("{} ({})", title.trim(), short(origin_id))
            }
            _ => short(origin_id).to_owned(),
        };
        let admin = if origin.is_some_and(|o| o.personal_assistant) {
            " (the user's personal assistant chat; this is not the user's own message)"
        } else if origin.is_some_and(|o| o.space_manager_space_id.is_some()) {
            " (the Space's Space Manager chat; this is not the user's own message)"
        } else if origin.is_some_and(|o| o.admin_space_id.is_some()) {
            " (an admin chat, granted by Mikey; this is not Mikey's own message)"
        } else if origin.is_some_and(|o| o.manager_scope_item_id.is_some()) {
            " (the project's manager chat; this is not the user's own message)"
        } else {
            ""
        };
        if target.parent_chat_id.as_deref() == Some(origin_id) {
            format!(
                "{} {label}{admin}. Reply to it with the Mast `report_to_parent` tool.]\n\n{text}",
                mast_proto::RELAYED_MESSAGE_PREFIX,
            )
        } else {
            format!(
                "{} {label}{admin}. Reply to it with the Mast `send_message` tool, chat {}.]\n\n{text}",
                mast_proto::RELAYED_MESSAGE_PREFIX,
                origin_id
            )
        }
    }

    /// Pick and perform the delivery the composer would.
    #[allow(clippy::too_many_arguments)] // flat delivery inputs; a params struct would reshape every caller
    async fn deliver(
        &self,
        chat: &Chat,
        space: Option<&Space>,
        harnesses: &[HarnessInfo],
        session: Option<&Session>,
        text: String,
        mode: &str,
        trail: DeliveryTrail<'_>,
    ) -> anyhow::Result<Value> {
        let DeliveryTrail { operation_id, source } = trail;
        let harness = chat
            .config
            .as_ref()
            .map(|c| c.harness)
            .map_or_else(|| default_harness(harnesses), Ok)?;
        let info = harnesses.iter().find(|h| h.id == harness);
        let (status, _) = status_of(session);
        let live = session
            .map(|s| {
                let stale = chrono::Utc::now() - s.updated_at > SESSION_STALE;
                if stale && s.status == SessionStatus::Working {
                    SessionStatus::Idle
                } else {
                    s.status
                }
            })
            .unwrap_or(SessionStatus::Idle);
        let chosen = match mode {
            "deferred_auto" if operation_id.is_some() => "auto",
            "auto" | "agent_auto" => match live {
                SessionStatus::Idle | SessionStatus::Errored => "run",
                SessionStatus::Working => {
                    if mode == "auto" && info.is_some_and(HarnessInfo::steers_mid_turn) {
                        "steer"
                    } else {
                        "queue"
                    }
                }
                SessionStatus::AwaitingInput => anyhow::bail!(
                    "chat {} is waiting for an answer; use respond_to_input (or mode 'queue' to hold this message for after the turn)",
                    short(&chat.id)
                ),
            },
            "run" | "steer" | "queue" | "held" => mode,
            other => anyhow::bail!("unknown mode {other:?}; expected auto, run, steer, or queue"),
        };
        let message_id = operation_id.map(|op| mast_proto::derive_id(op, mast_proto::roles::MESSAGE));
        let command_id = operation_id.map(|op| mast_proto::derive_id(op, mast_proto::roles::COMMAND));
        let id = if let (Some(message_id), Some(command_id)) = (message_id, command_id) {
            match chosen {
                "auto" => {
                    let command = SessionCommandPayload::AutoMessage {
                        request: run_request(chat, space, harness, text), message_id, instructions: None,
                    };
                    let mut params = json!({"chatId": chat.id, "commandId": command_id, "command": command});
                    if let Some(source) = source { params["sourceChatId"] = json!(source); }
                    self.mast.call(methods::QUEUE_COMMAND, params).await?;
                    command_id
                }
                "run" | "steer" => {
                    let command = if chosen == "run" {
                        SessionCommandPayload::Run { request: run_request(chat, space, harness, text), message_id }
                    } else { SessionCommandPayload::Steer { prompt: text, message_id: Some(message_id) } };
                    let mut params = json!({"chatId": chat.id, "commandId": command_id, "command": command});
                    if let Some(source) = source { params["sourceChatId"] = json!(source); }
                    self.mast.call(methods::QUEUE_COMMAND, params).await?;
                    command_id
                }
                "held" => {
                    let mut params = json!({"chatId": chat.id, "messageId": message_id, "text": text, "holdUntilWork": true});
                    if let Some(source) = source { params["sourceChatId"] = json!(source); }
                    self.mast.call(methods::QUEUE_MESSAGE, params).await?;
                    message_id
                }
                _ => {
                    let mut params = json!({"chatId": chat.id, "messageId": message_id, "text": text, "holdForTurnEnd": true});
                    if let Some(source) = source { params["sourceChatId"] = json!(source); }
                    self.mast.call(methods::QUEUE_MESSAGE, params).await?;
                    message_id
                }
            }
        } else { match chosen {
            "run" => {
                let request = run_request(chat, space, harness, text);
                self.mast
                    .queue_command_from(
                        &chat.id,
                        &SessionCommandPayload::Run {
                            request,
                            message_id: uuid::Uuid::new_v4().to_string(),
                        },
                        source,
                    )
                    .await?
            }
            "steer" => {
                self.mast
                    .queue_command_from(
                        &chat.id,
                        &SessionCommandPayload::Steer {
                            prompt: text,
                            message_id: Some(uuid::Uuid::new_v4().to_string()),
                        },
                        source,
                    )
                    .await?
            }
            "held" => anyhow::bail!("holdUntilWork needs an idempotencyKey"),
            _ => self.mast.queue_message_from(&chat.id, &text, source).await?,
        }};
        Ok(json!({
            "delivery": chosen,
            "id": id,
            "chatStatusAtSend": status,
        }))
    }

    /// Wait, then report the outcome with the assistant messages that
    /// landed since `since_millis`, or a preview of the last reply for a standalone wait.
    async fn await_turn(
        &self,
        chat: &Chat,
        baseline: Option<&Session>,
        requested_secs: Option<u64>,
        since_millis: Option<i64>,
    ) -> anyhow::Result<Value> {
        let started = std::time::Instant::now();
        let (outcome, session) = self
            .mast
            .wait_for_turn(
                chat,
                baseline,
                since_millis.is_some(),
                wait_duration(requested_secs),
            )
            .await?;
        let elapsed_secs = started.elapsed().as_secs();
        let entries = self.mast.transcript(&chat.id).await.unwrap_or_default();
        let rendered = render_entries(
            &entries,
            RenderOptions {
                include_tools: since_millis.is_some(),
                ..RenderOptions::default()
            },
        );
        let assistants = || rendered.iter().filter(|m| m.role == mast_doc::MessageRole::Assistant);
        let mut replies: Vec<RenderedMessage> = since_millis.map_or_else(Vec::new, |since| {
            assistants()
                .filter(|m| m.created_at >= since.saturating_sub(2_000))
                .cloned()
                .collect()
        });
        if replies.is_empty() {
            // Prefer the last assistant message that has text: a tool-only
            // last message renders empty without tool lines.
            let last = assistants()
                .rfind(|m| !m.text.trim().is_empty())
                .or_else(|| assistants().next_back());
            replies.extend(last.cloned());
        }
        let (status, _) = status_of(session.as_ref());
        let pending_input = last_pending_input(&rendered);
        let working = session
            .as_ref()
            .is_some_and(|s| s.status == SessionStatus::Working);
        let mut preview_chars = None;
        let (replies, truncated) = if since_millis.is_none() {
            if let Some(reply) = replies.last_mut() {
                let chars = reply.text.chars().count();
                if chars > WAIT_REPLY_CHARS
                    && let Some((start, _)) = reply.text.char_indices().nth(chars - WAIT_REPLY_CHARS)
                {
                    preview_chars = Some(chars);
                    reply.text.drain(..start);
                }
            }
            (replies, preview_chars.is_some())
        } else {
            let (replies, dropped) = cap_messages(replies, MAX_MESSAGE_BYTES, MAX_RESULT_BYTES);
            let truncated = dropped > 0 || replies.iter().any(|m| m.text_omitted_bytes.is_some());
            (replies, truncated)
        };
        let mut turn = json!({
            "outcome": outcome,
            "status": status,
            "awaitingInput": session.as_ref().and_then(|s| s.awaiting_input.as_ref()),
            "lastTurnToolFailures": session.as_ref().and_then(|s| s.last_turn_tool_failures.as_ref()),
            "timedOut": outcome == TurnOutcome::TimedOut,
            "pendingInput": pending_input,
            "replies": replies,
        });
        if outcome == TurnOutcome::TimedOut && working {
            let session = session.as_ref().expect("working implies a session");
            turn["status"] = json!("stillRunning");
            turn["turnId"] = json!(format!(
                "{}:{}",
                chat.id,
                session.started_at.map_or(0, |t| t.timestamp_millis())
            ));
            turn["elapsedSecs"] = json!(elapsed_secs);
            turn["hint"] = json!("The turn is still running; call wait_for_turn again.");
        }
        if wait_was_capped(requested_secs) && outcome == TurnOutcome::TimedOut {
            turn["waitCappedAtSecs"] = json!(WAIT_CAP.as_secs());
        }
        if truncated {
            turn["truncated"] = json!(true);
            turn["truncatedHint"] = if let Some(chars) = preview_chars {
                turn["chars"] = json!(chars);
                json!("The head of the reply was dropped; the tail is shown. Use read_chat for the full reply.")
            } else {
                json!("Only the tail of a long reply is returned; read earlier messages with read_chat.")
            };
        }
        Ok(turn)
    }
}

/// Which chats an agent-mode call may target. The personal assistant
/// reaches every chat for each of these (see `reach_chat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Only chats the caller created (`parentChatId` = the caller).
    Child,
    /// Those, or the caller itself (`get_chat`, the `list_chats` parent
    /// filter). An admin chat also reaches every chat of its Space.
    SelfOrChild,
    /// Children and non-archived chats in the caller's item or project scope.
    CommunicationScope,
    /// Communication scope and the caller's parent.
    MessageScope,
    /// Communication scope and the caller itself.
    ReadScope,
    /// `archive_chat`: children, the workers in the caller's project scope, or
    /// (admin chats) any chat of the Space.
    ArchiveScope,
}

/// Whether the token's Chat may reach `chat`: one it created (Mast-created
/// children carry the creating Chat as `parentChatId`), or itself.
/// Whether a chat key is the `whoami` alias for the caller's own chat.
fn leaf_role(role: Option<mast_proto::AgentRoleProfile>) -> bool {
    matches!(role, Some(mast_proto::AgentRoleProfile::Worker | mast_proto::AgentRoleProfile::Verifier))
}

/// The tools of `names` the caller's role catalog lists; none outside a chat.
fn visible_tools(origin: Option<&AgentOrigin>, names: &[&'static str]) -> Value {
    let Some(origin) = origin else { return json!([]) };
    json!(names
        .iter()
        .filter(|name| tool_catalog::tool_visible_to(tool_catalog::CatalogIdentity::of(Some(origin)), name))
        .collect::<Vec<_>>())
}

fn is_whoami(key: &str) -> bool {
    key.trim().eq_ignore_ascii_case("whoami")
}

/// The engine-side reach of an agent chat (see `reach_chat`).
enum ReachScope {
    /// The personal assistant reaches every chat of every Space.
    Everything,
    /// A project manager: its project's chats, and (with `up`) the live
    /// Managers of the projects enclosing its own and its parent chat.
    Manager {
        up: bool,
        managed: Vec<String>,
        enclosing: Vec<String>,
    },
    /// Any other agent chat.
    Agent {
        project_chats: Vec<String>,
        handoff_sources: Vec<String>,
    },
}

impl ReachScope {
    /// The chats of `rows` this caller may target with `reach`. Each row is
    /// judged on its own, except the caller's parent, which comes from the
    /// caller's own row (so a narrowed `rows` must include it).
    fn filter(
        &self,
        origin: &AgentOrigin,
        reach: Reach,
        allow_self: bool,
        admin_ok: bool,
        rows: Vec<Chat>,
    ) -> Vec<Chat> {
        match self {
            // Itself only where the reach allows it.
            Self::Everything => rows
                .into_iter()
                .filter(|c| allow_self || c.id != origin.chat_id)
                .collect(),
            // A project manager reaches the chats of its own project (and
            // itself where the reach allows it), never a child or project
            // route that points elsewhere. Archived ones only where that is
            // the point (reading, listing, archiving and un-archiving). To
            // message and read only, it also reaches the live Managers of the
            // projects enclosing its own and its parent chat (never to
            // archive, interrupt or respond), so manager-to-manager contact
            // goes up the outline.
            Self::Manager { up, managed, enclosing } => {
                let archived_ok = matches!(reach, Reach::ReadScope | Reach::SelfOrChild | Reach::ArchiveScope);
                rows.into_iter()
                    .filter(|c| {
                        (allow_self && c.id == origin.chat_id)
                            || (managed.contains(&c.id) && (archived_ok || !c.archived))
                            || (*up
                                && !c.archived
                                && c.id != origin.chat_id
                                && c.space_id.as_deref() == Some(origin.space_id.as_str())
                                && enclosing.contains(&c.id))
                    })
                    .collect()
            }
            Self::Agent { project_chats, handoff_sources } => {
                let parent = (reach == Reach::MessageScope)
                    .then(|| {
                        rows.iter()
                            .find(|c| c.id == origin.chat_id)
                            .and_then(|c| c.parent_chat_id.clone())
                    })
                    .flatten();
                rows.into_iter()
                    .filter(|c| {
                        if matches!(reach, Reach::CommunicationScope | Reach::MessageScope)
                            && c.id == origin.chat_id
                        {
                            return false;
                        }
                        reachable(origin, c, allow_self, admin_ok)
                            || (reach == Reach::ArchiveScope && admin_reaches(origin, c))
                            || (!c.archived
                                && c.space_id.as_deref() == Some(origin.space_id.as_str())
                                && parent.as_deref() == Some(c.id.as_str()))
                            || (!c.archived && project_chats.contains(&c.id))
                            || (reach == Reach::ReadScope
                                && c.space_id.as_deref() == Some(origin.space_id.as_str())
                                && handoff_sources.contains(&c.id))
                    })
                    .collect()
            }
        }
    }
}

fn reachable(origin: &AgentOrigin, chat: &Chat, allow_self: bool, admin_ok: bool) -> bool {
    chat.parent_chat_id.as_deref() == Some(origin.chat_id.as_str())
        || (allow_self && chat.id == origin.chat_id)
        || (admin_ok && !chat.archived && admin_reaches(origin, chat))
}

/// An admin chat (a live user grant, re-checked at every authenticate) reaches
/// the chats of its granted Space, never another Space's.
fn admin_reaches(origin: &AgentOrigin, chat: &Chat) -> bool {
    origin
        .admin_space_id
        .as_deref()
        .is_some_and(|space| chat.space_id.as_deref() == Some(space))
}

fn check_existing_posture(chat: &Chat, args: &CreateChatArgs) -> anyhow::Result<()> {
    let config = chat.config.as_ref();
    if let Some(raw) = args.sandbox.as_deref() {
        let requested: SandboxLevel = parse_enum("sandbox", raw).map_err(anyhow::Error::msg)?;
        let actual = config.map_or(SandboxLevel::WorkspaceWrite, |c| c.sandbox);
        if requested != actual {
            anyhow::bail!(
                "sandbox refused: existing chat uses {}; pass newChat with a fresh key to start a separate chat",
                sandbox_name(actual)
            );
        }
    }
    if let Some(requested) = args.auto_approve
        && requested != config.is_some_and(|c| c.auto_approve)
    {
        anyhow::bail!(
            "autoApprove refused: existing chat has a different approval mode; \
             pass newChat with a fresh key to start a separate chat"
        );
    }
    Ok(())
}

/// The `contextWindow` model option for a request, checked against the model's
/// catalog (see [`resolve_context_window`]). Out of `create_chat` for the same
/// stack-frame reason as [`add_failover_report`].
#[inline(never)]
fn context_window_options(
    requested: Option<&Value>,
    harness: HarnessId,
    model: Option<&String>,
    catalog: Option<&anyhow::Result<Vec<mast_proto::Model>>>,
) -> anyhow::Result<serde_json::Map<String, Value>> {
    let mut model_options = serde_json::Map::new();
    if let Some(window) = requested {
        let window = match window {
            Value::String(s) => s.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            _ => anyhow::bail!("contextWindow must be a token count or \"default\""),
        };
        if model.is_none() {
            anyhow::bail!(
                "pass `model` with contextWindow: {harness:?} has no default model, so its \
                 context choices cannot be checked"
            );
        }
        let models = match catalog {
            Some(Ok(models)) => models,
            Some(Err(e)) => anyhow::bail!("could not check contextWindow: {e}"),
            None => anyhow::bail!("could not check contextWindow: no model catalog"),
        };
        let choices: Vec<&str> = models
            .iter()
            .filter(|m| Some(&m.id) == model)
            .flat_map(|m| &m.options)
            .filter(|o| o.id == "contextWindow")
            .flat_map(|o| &o.choices)
            .map(|c| c.id.as_str())
            .collect();
        let window = resolve_context_window(&window, &choices).ok_or_else(|| anyhow::anyhow!(
            "contextWindow {window:?} is not offered by {harness:?} for this model; \
             available: {} (see list_models)",
            if choices.is_empty() { "none".to_owned() } else { choices.join(", ") }
        ))?;
        model_options.insert("contextWindow".into(), Value::String(window));
    }
    Ok(model_options)
}

/// Say what was asked for next to what runs and, when the quota broker moved
/// the launch, why. Out of `create_chat` so its (debug-build) stack frame stays
/// small: the in-process engine tests run it beside the engine's own frames.
#[inline(never)]
fn add_failover_report(
    result: &mut Value,
    requested_harness: HarnessId,
    requested_model: Option<String>,
    requested_reasoning: Option<ReasoningLevel>,
    launched: Option<&Value>,
) {
    result["requested"] = json!({ "harness": requested_harness, "model": requested_model, "reasoning": requested_reasoning });
    let failover = launched.and_then(|r| r.get("failover")).filter(|f| f.is_object());
    result["failedOver"] = json!(failover.is_some());
    if let Some(failover) = failover {
        result["failover"] = failover.clone();
    }
}

/// The harness's own spelling of the requested context window. `200k`,
/// `200000` and `200K` are one size; Claude Code lists `200k` and Codex
/// `200000`, so the request is matched by tokens and the catalog's choice id
/// is what is stored. `None` when the model does not offer that size.
fn resolve_context_window(requested: &str, choices: &[&str]) -> Option<String> {
    if let Some(exact) = choices.iter().find(|c| **c == requested) {
        return Some((*exact).to_owned());
    }
    let tokens = mast_proto::parse_context_window_tokens(requested)?;
    choices
        .iter()
        .find(|c| mast_proto::parse_context_window_tokens(c) == Some(tokens))
        .map(|c| (*c).to_owned())
}

/// Permissiveness order of sandbox levels.
fn sandbox_rank(level: SandboxLevel) -> u8 {
    match level {
        SandboxLevel::ReadOnly => 0,
        SandboxLevel::WorkspaceWrite => 1,
        SandboxLevel::DangerFullAccess => 2,
    }
}

fn sandbox_name(level: SandboxLevel) -> &'static str {
    match level {
        SandboxLevel::ReadOnly => "read-only",
        SandboxLevel::WorkspaceWrite => "workspace-write",
        SandboxLevel::DangerFullAccess => "danger-full-access",
    }
}

/// Whether `path` is absolute, has no `..`, and lies at or under one of
/// `roots` (component-wise).
fn path_within_any(path: &str, roots: &[Option<&str>]) -> bool {
    let path = std::path::Path::new(path);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    roots
        .iter()
        .flatten()
        .map(std::path::Path::new)
        .any(|root| root.is_absolute() && path.starts_with(root))
}

/// The Run a composer send would queue for `chat` (its own config and cwd;
/// the host overwrites the cwd of an execution-bound Chat).
fn run_request(chat: &Chat, space: Option<&Space>, harness: HarnessId, text: String) -> RunRequest {
    let config = chat.config.clone();
    let cwd = chat
        .cwd
        .clone()
        .or_else(|| space.map(|s| s.path.clone()))
        .unwrap_or_else(|| "~".into());
    RunRequest {
        origin: Default::default(),
        scheduled_task: None, scheduled_notion_writes: None, approval_rules: config.as_ref().is_some_and(|c| c.approval_rules),
        prompt: text,
        harness: Some(harness),
        model: config.as_ref().and_then(|c| c.model.clone()),
        reasoning: config.as_ref().and_then(|c| c.reasoning),
        model_options: config
            .as_ref()
            .map(|c| c.model_options.clone())
            .unwrap_or_default(),
        cwd,
        sandbox: config
            .as_ref()
            .map(|c| c.sandbox)
            .unwrap_or(SandboxLevel::WorkspaceWrite),
        // The chat's own approval mode (default Ask).
        auto_approve: config.as_ref().is_some_and(|c| c.auto_approve),
        resume: None,
        fork_from: None,
        attachments: Vec::new(),
        worktree: None,
        instructions: None,
    }
}

/// claude-code when it is offered here, else the first available harness.
fn default_harness(harnesses: &[HarnessInfo]) -> anyhow::Result<HarnessId> {
    if harnesses.is_empty() {
        return Ok(HarnessId::ClaudeCode);
    }
    harnesses
        .iter()
        .find(|h| h.id == HarnessId::ClaudeCode && h.available())
        .or_else(|| {
            harnesses
                .iter()
                .find(|h| h.available() && h.id != HarnessId::Mock)
        })
        .map(|h| h.id)
        .ok_or_else(|| {
            anyhow::anyhow!("no harness is available on this device (see list_harnesses)")
        })
}

/// Whether a pending input question is an approval prompt (rather than a plain
/// clarifying question). Matches both structured approval fields and legacy
/// provider headers.
fn is_approval_question(question: &mast_proto::UserInputQuestion) -> bool {
    let header = question.header.trim_end_matches(" (subagent)");
    question.is_approval()
        || matches!(
            header,
            "Approve command"
                | "Approve permissions"
                | "Approve file change"
                | "Approve tool"
                | "Permission"
                | "MCP server request"
        )
}

fn is_denial_answer(answer: &UserInputAnswer) -> bool {
    !answer.labels.is_empty()
        && answer
            .labels
            .iter()
            .all(|label| label.eq_ignore_ascii_case("no"))
}

/// Fail-closed Space `ApprovalRule` check for `respond_to_input` under Rules
/// mode. Any construct that cannot be verified conservatively fails closed.
fn command_matches_space_approval_rules(
    details: &mast_proto::CommandApproval,
    target_harness: Option<HarnessId>,
    space_path: &str,
    rules: &[mast_proto::work_outline::ApprovalRule],
) -> bool {
    use mast_proto::work_outline::ApprovalRuleHarness;
    use std::path::Path;

    let rule_harness = match target_harness {
        Some(HarnessId::Codex) => ApprovalRuleHarness::Codex,
        Some(HarnessId::ClaudeCode) => ApprovalRuleHarness::ClaudeCode,
        _ => return false,
    };
    let Some(cwd) = details.cwd.as_deref() else {
        return false;
    };
    let (Ok(canonical_cwd), Ok(canonical_space)) =
        (Path::new(cwd).canonicalize(), Path::new(space_path).canonicalize())
    else {
        return false;
    };
    if !canonical_cwd.starts_with(&canonical_space) {
        return false;
    }
    let Some((assignments, argv)) = parse_approval_command_single(&details.command) else {
        return false;
    };
    if !passes_approval_safety_rails(&argv) {
        return false;
    }
    let read_only_probe = is_read_only_approval_probe(&argv);
    rules.iter().any(|rule| {
        if !rule.enabled
            || (rule.harness != ApprovalRuleHarness::Any && rule.harness != rule_harness)
        {
            return false;
        }
        // Fail closed on rules requiring regex or repository-executable
        // verification that MCP cannot evaluate directly.
        if rule.command_regex.is_some() || rule.argv_prefix.is_empty() {
            return false;
        }
        if !argv.starts_with(&rule.argv_prefix) {
            return false;
        }
        let mut configured_assignments = false;
        if let Some(policy) = &rule.constraints {
            if policy.repository_executable.is_some() {
                return false;
            }
            if let Some(expected) = &policy.environment {
                let mut expected = expected.clone();
                let mut actual = assignments.clone();
                expected.sort();
                actual.sort();
                if expected != actual {
                    return false;
                }
                configured_assignments = true;
            }
        }
        if !configured_assignments {
            if read_only_probe && !assignments.is_empty() {
                return false;
            }
            if assignments.iter().any(|assignment| {
                let name = assignment.split_once('=').map(|(k, _)| k).unwrap_or("");
                !matches!(
                    name,
                    "HOME" | "CLAUDE_CONFIG_DIR" | "CODEX_HOME" | "CARGO_TARGET_DIR"
                )
            }) {
                return false;
            }
        }
        if rule.require_isolated_home && !has_isolated_approval_home(&assignments) {
            return false;
        }
        if let Some(scope) = &rule.cwd_scope {
            let Ok(canonical_scope) = Path::new(scope).canonicalize() else {
                return false;
            };
            if !canonical_scope.starts_with(&canonical_space)
                || !canonical_cwd.starts_with(&canonical_scope)
            {
                return false;
            }
        }
        true
    })
}

fn parse_approval_command_single(command: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let words = match command {
        Value::String(script) => parse_plain_command_words(script)?,
        Value::Array(items) => {
            let raw: Vec<String> = items
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
            if raw.len() == 3
                && matches!(
                    raw[0].as_str(),
                    "/bin/sh"
                        | "/bin/bash"
                        | "/bin/zsh"
                        | "/usr/bin/sh"
                        | "/usr/bin/bash"
                        | "/usr/bin/zsh"
                )
                && matches!(raw[1].as_str(), "-c" | "-lc")
            {
                parse_plain_command_words(&raw[2])?
            } else {
                raw
            }
        }
        _ => return None,
    };
    if words.is_empty()
        || words
            .iter()
            .any(|w| w.contains('$') || w.contains('\0') || w.contains('\n') || w.contains('\r'))
    {
        return None;
    }
    let mut assignments = Vec::new();
    let mut rest = words.as_slice();
    while let Some(word) = rest.first() {
        let Some((name, _)) = word.split_once('=') else {
            break;
        };
        let mut chars = name.chars();
        let valid_name = chars
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            && chars.all(|c| c == '_' || c.is_ascii_alphanumeric());
        if !valid_name {
            break;
        }
        assignments.push(word.clone());
        rest = &rest[1..];
    }
    if rest.is_empty() {
        return None;
    }
    Some((assignments, rest.to_vec()))
}

fn parse_plain_command_words(script: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = script.chars();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some('\0') | None => return None,
                        Some(c) => current.push(c),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('$' | '`' | '\\' | '\n' | '\r' | '\0') | None => return None,
                        Some(c) => current.push(c),
                    }
                }
            }
            ';' | '|' | '&' | '>' | '<' | '`' | '$' | '(' | ')' | '\\' | '\n' | '\r' | '\0' => {
                return None;
            }
            other => {
                in_word = true;
                current.push(other);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    (!words.is_empty()).then_some(words)
}

fn passes_approval_safety_rails(argv: &[String]) -> bool {
    if argv.is_empty() {
        return false;
    }
    if argv.iter().any(|arg| {
        let lower = arg.to_ascii_lowercase();
        arg.contains("sudo")
            || arg.contains("rm -rf")
            || arg.contains("git push")
            || [".claude", ".codex", ".zeron", ".mast"]
                .iter()
                .any(|dir| lower.contains(dir))
    }) || argv.windows(2).any(|pair| {
        (pair[0] == "git" && pair[1] == "push")
            || (pair[0] == "rm" && matches!(pair[1].as_str(), "-rf" | "-fr"))
    }) {
        return false;
    }
    let Some(program) = std::path::Path::new(&argv[0])
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return false;
    };
    if matches!(
        program.as_str(),
        "rm" | "sudo"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "curl"
            | "wget"
            | "python"
            | "python3"
            | "perl"
            | "ruby"
            | "node"
            | "npm"
            | "npx"
            | "pnpm"
            | "yarn"
            | "brew"
            | "pip"
            | "pip3"
    ) {
        return false;
    }
    let read_only = is_read_only_approval_probe(argv);
    if !matches!(program.as_str(), "cargo" | "ps" | "pgrep" | "rg" | "head" | "cut" | "ulimit")
        && !read_only
        && argv[0] != "scripts/ui-preview.sh"
    {
        return false;
    }
    if argv[0] != program
        && argv[0] != "scripts/ui-preview.sh"
        && !matches!(
            argv[0].as_str(),
            "/bin/ps" | "/usr/bin/pgrep" | "/usr/bin/head"
        )
    {
        return false;
    }
    if program == "cargo" {
        if !matches!(
            argv.get(1).map(String::as_str),
            Some("test" | "nextest" | "build" | "check" | "clippy")
        ) {
            return false;
        }
        let mut args = argv.iter().skip(2);
        while let Some(arg) = args.next() {
            let value = if arg == "--config" {
                args.next().map(String::as_str)
            } else {
                arg.strip_prefix("--config=")
            };
            if arg == "--config" || arg.starts_with("--config=") {
                let Some((key, _)) = value.and_then(|v| v.split_once('=')) else {
                    return false;
                };
                let key = key.to_ascii_lowercase();
                if key.contains("registry")
                    || key.contains("registries")
                    || key.contains("net")
                    || key.contains("source")
                {
                    return false;
                }
            }
        }
        if argv.get(1).map(String::as_str) == Some("nextest")
            && argv
                .iter()
                .skip(2)
                .take_while(|arg| arg.as_str() != "--")
                .any(|arg| {
                    matches!(
                        arg.as_str(),
                        "install" | "publish" | "login" | "add" | "update"
                    )
                })
        {
            return false;
        }
    }
    !(program == "rg" && (argv.len() != 2 || argv[1].starts_with('-')))
}

fn is_read_only_approval_probe(argv: &[String]) -> bool {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    matches!(
        words.as_slice(),
        ["df", "-Pk", "."]
            | ["git", "worktree", "list"]
            | ["git", "status", "--short", "--branch"]
            | ["git", "rev-parse", "HEAD"]
    )
}

fn has_isolated_approval_home(assignments: &[String]) -> bool {
    let Ok(tmp_root) = std::path::Path::new("/tmp").canonicalize() else {
        return false;
    };
    ["HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"]
        .iter()
        .all(|name| {
            assignments
                .iter()
                .rev()
                .find_map(|assignment| {
                    let (key, value) = assignment.split_once('=')?;
                    (key == *name).then_some(value)
                })
                .is_some_and(|value| {
                    let path = std::path::Path::new(value);
                    path.is_absolute()
                        && path
                            .canonicalize()
                            .is_ok_and(|p| p.starts_with(&tmp_root) && p != tmp_root)
                })
        })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod model_stats_tool_tests {
    use super::*;
    use async_trait::async_trait;
    use mast_rpc::{RpcError, RpcReply, RpcService, memory_client};

    struct StatsWorld(Value);

    #[async_trait]
    impl RpcService for StatsWorld {
        async fn handle(&self, method: &str, _params: Value) -> Result<RpcReply, RpcError> {
            match method {
                methods::GET_MODEL_STATS => Ok(RpcReply::Value(self.0.clone())),
                other => Err(RpcError::Failed(format!("unexpected method {other}"))),
            }
        }
    }

    #[tokio::test]
    async fn model_stats_tool_returns_recommendations_additively() {
        let reply = json!({
            "ledgerAvailable": true,
            "models": [{"model": "m", "runs": 3}],
            "recommendations": {
                "ledgerAvailable": true,
                "dataAsOf": 1,
                "recommendations": [{"role": "worker", "model": "m"}]
            }
        });
        let tools = Tools::new(Arc::new(Mast::with_client(
            memory_client(Arc::new(StatsWorld(reply.clone()))),
            None,
        )));
        let got = tools.call("model_stats", json!({})).await.unwrap();
        assert_eq!(got["models"], reply["models"], "existing fields are untouched");
        assert_eq!(got["recommendations"], reply["recommendations"]);
    }
}

#[cfg(test)]
mod respond_to_input_posture_tests {
    use super::*;
    use async_trait::async_trait;
    use futures::StreamExt;
    use mast_proto::work_outline::{ApprovalRule, ApprovalRuleHarness};
    use mast_rpc::{RpcError, RpcReply, RpcService, memory_client};
    use std::sync::Mutex;

    struct PostureWorld {
        space_path: String,
        parent_sandbox: &'static str,
        parent_auto_approve: bool,
        parent_approval_rules: bool,
        child_harness: &'static str,
        pending_questions: Value,
        approval_rules: Vec<ApprovalRule>,
        queued: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl RpcService for PostureWorld {
        async fn handle(&self, method: &str, params: Value) -> Result<RpcReply, RpcError> {
            // A tokened write goes through the engine's `agent_rpc`: this world runs the call it names.
            if method == agent_tools::TOOL_CALL_METHOD && params["tool"] == agent_tools::tools::AGENT_RPC {
                let inner = params["arguments"]["method"].as_str().unwrap_or_default().to_owned();
                return self.handle(&inner, params["arguments"]["params"].clone()).await;
            }
            let stream = |v: Value| RpcReply::Stream(futures::stream::iter(vec![v]).boxed());
            Ok(match method {
                agent_tools::AUTHENTICATE_METHOD => RpcReply::Value(json!({
                    "chatId": "chat-parent", "runId": "run-1",
                    "spaceId": "space-1", "deviceId": "dev-local"
                })),
                methods::WATCH_SPACES => stream(json!([{
                    "id": "space-1", "deviceId": "dev-local", "path": self.space_path,
                    "gitDetected": true, "createdAt": "2026-09-01T00:00:00Z"
                }])),
                methods::WATCH_CHATS => stream(json!([
                    {
                        "id": "chat-parent", "deviceId": "dev-local", "title": "Parent",
                        "archived": false, "spaceId": "space-1",
                        "config": {
                            "harness": "claude-code", "model": "opus", "reasoning": null,
                            "sandbox": self.parent_sandbox,
                            "autoApprove": self.parent_auto_approve,
                            "approvalRules": self.parent_approval_rules
                        },
                        "createdAt": "2026-09-01T00:00:00Z"
                    },
                    {
                        "id": "chat-child", "deviceId": "dev-local", "title": "Child",
                        "parentChatId": "chat-parent",
                        "archived": false, "spaceId": "space-1",
                        "config": {
                            "harness": self.child_harness, "model": "opus", "reasoning": null,
                            "sandbox": "workspace-write",
                            "autoApprove": false,
                            "approvalRules": false
                        },
                        "createdAt": "2026-09-02T00:00:00Z"
                    }
                ])),
                methods::WATCH_DOC_MESSAGES => stream(json!({ "reset": [{
                    "id": "a1", "role": "assistant", "createdAt": 2, "deviceId": "dev-local",
                    "status": "streaming",
                    "parts": [{
                        "kind": "input", "id": "i1", "requestId": "req-1",
                        "questions": self.pending_questions, "resolved": false
                    }]
                }]})),
                methods::WATCH_WORK_OUTLINE => {
                    let snap = mast_proto::WorkOutlineSnapshot {
                        space_id: "space-1".into(),
                        space_settings: mast_proto::WorkOutlineSpaceSettings {
                            approval_rules: self.approval_rules.clone(),
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    stream(serde_json::to_value(snap).unwrap())
                }
                methods::QUEUE_COMMAND => {
                    self.queued.lock().unwrap().push(params);
                    RpcReply::Value(json!({ "commandId": "cmd-1" }))
                }
                other => return Err(RpcError::Failed(format!("unexpected method {other}"))),
            })
        }
    }

    fn command_approval_question(command: Value, cwd: &str) -> Value {
        json!([{
            "id": "q-cmd",
            "header": "Approve command",
            "question": "Run command?",
            "options": ["Yes", "No"],
            "multiSelect": false,
            "approvalScope": "visible",
            "commandApproval": {
                "command": command,
                "cwd": cwd
            }
        }])
    }

    fn rule(enabled: bool, harness: ApprovalRuleHarness, prefix: &[&str]) -> ApprovalRule {
        ApprovalRule {
            id: "rule-1".into(),
            label: "Cargo test".into(),
            created_by: "user".into(),
            harness,
            enabled,
            argv_prefix: prefix.iter().map(|s| (*s).to_owned()).collect(),
            command_regex: None,
            cwd_scope: None,
            require_isolated_home: false,
            constraints: None,
            hit_count: 0,
            last_used_at: None,
        }
    }

    fn make_tools(world: Arc<PostureWorld>) -> Tools {
        let client = memory_client(world);
        Tools::new(Arc::new(Mast::with_client(client, Some("tok-parent".into()))))
    }

    #[tokio::test]
    async fn ask_mode_parent_cannot_approve_child_command_but_can_deny() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let world = Arc::new(PostureWorld {
            space_path: path.clone(),
            parent_sandbox: "workspace-write",
            parent_auto_approve: false,
            parent_approval_rules: false,
            child_harness: "codex",
            pending_questions: command_approval_question(json!("cargo test -p mast-mcp"), &path),
            approval_rules: vec![rule(true, ApprovalRuleHarness::Any, &["cargo", "test"])],
            queued: Mutex::new(Vec::new()),
        });
        let tools = make_tools(world.clone());

        let err = tools
            .call(
                "respond_to_input",
                json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["Yes"]}]}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("Ask-mode"), "{err}");
        assert!(world.queued.lock().unwrap().is_empty());

        tools
            .call(
                "respond_to_input",
                json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["No"]}]}),
            )
            .await
            .unwrap();
        assert_eq!(world.queued.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn auto_mode_writable_parent_can_approve_but_read_only_auto_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let writable = Arc::new(PostureWorld {
            space_path: path.clone(),
            parent_sandbox: "workspace-write",
            parent_auto_approve: true,
            parent_approval_rules: false,
            child_harness: "codex",
            pending_questions: command_approval_question(json!("cargo test -p mast-mcp"), &path),
            approval_rules: vec![],
            queued: Mutex::new(Vec::new()),
        });
        make_tools(writable.clone())
            .call(
                "respond_to_input",
                json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["Yes"]}]}),
            )
            .await
            .unwrap();
        assert_eq!(writable.queued.lock().unwrap().len(), 1);

        let read_only = Arc::new(PostureWorld {
            space_path: path.clone(),
            parent_sandbox: "read-only",
            parent_auto_approve: true,
            parent_approval_rules: false,
            child_harness: "codex",
            pending_questions: command_approval_question(json!("cargo test -p mast-mcp"), &path),
            approval_rules: vec![],
            queued: Mutex::new(Vec::new()),
        });
        let err = make_tools(read_only.clone())
            .call(
                "respond_to_input",
                json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["Yes"]}]}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("read-only"), "{err}");
        assert!(read_only.queued.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rules_mode_parent_approves_only_commands_matching_enabled_space_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();

        // Matching enabled rule succeeds.
        let allowed = Arc::new(PostureWorld {
            space_path: path.clone(),
            parent_sandbox: "workspace-write",
            parent_auto_approve: false,
            parent_approval_rules: true,
            child_harness: "codex",
            pending_questions: command_approval_question(
                json!(["/bin/bash", "-lc", "cargo test -p mast-mcp"]),
                &path,
            ),
            approval_rules: vec![rule(true, ApprovalRuleHarness::Codex, &["cargo", "test"])],
            queued: Mutex::new(Vec::new()),
        });
        make_tools(allowed.clone())
            .call(
                "respond_to_input",
                json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["Yes"]}]}),
            )
            .await
            .unwrap();
        assert_eq!(allowed.queued.lock().unwrap().len(), 1);

        // Disabled rule is refused.
        let disabled = Arc::new(PostureWorld {
            space_path: path.clone(),
            parent_sandbox: "workspace-write",
            parent_auto_approve: false,
            parent_approval_rules: true,
            child_harness: "codex",
            pending_questions: command_approval_question(json!("cargo test -p mast-mcp"), &path),
            approval_rules: vec![rule(false, ApprovalRuleHarness::Codex, &["cargo", "test"])],
            queued: Mutex::new(Vec::new()),
        });
        assert!(
            make_tools(disabled.clone())
                .call(
                    "respond_to_input",
                    json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["Yes"]}]}),
                )
                .await
                .is_err()
        );
        assert!(disabled.queued.lock().unwrap().is_empty());

        // Non-matching command (or shell chain) is refused.
        let chained = Arc::new(PostureWorld {
            space_path: path.clone(),
            parent_sandbox: "workspace-write",
            parent_auto_approve: false,
            parent_approval_rules: true,
            child_harness: "codex",
            pending_questions: command_approval_question(
                json!("cargo test && rm -rf /tmp/x"),
                &path,
            ),
            approval_rules: vec![rule(true, ApprovalRuleHarness::Any, &["cargo", "test"])],
            queued: Mutex::new(Vec::new()),
        });
        assert!(
            make_tools(chained.clone())
                .call(
                    "respond_to_input",
                    json!({"chat": "chat-child", "answers": [{"question_id": "q-cmd", "labels": ["Yes"]}]}),
                )
                .await
                .is_err()
        );
        assert!(chained.queued.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ask_mode_parent_can_still_answer_non_approval_questions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().to_owned();
        let world = Arc::new(PostureWorld {
            space_path: path,
            parent_sandbox: "workspace-write",
            parent_auto_approve: false,
            parent_approval_rules: false,
            child_harness: "claude-code",
            pending_questions: json!([{
                "id": "q-choice",
                "header": "Approach",
                "question": "Use option A?",
                "options": ["Yes", "No"],
                "multiSelect": false
            }]),
            approval_rules: vec![],
            queued: Mutex::new(Vec::new()),
        });
        make_tools(world.clone())
            .call(
                "respond_to_input",
                json!({"chat": "chat-child", "answers": [{"question_id": "q-choice", "labels": ["Yes"]}]}),
            )
            .await
            .unwrap();
        assert_eq!(world.queued.lock().unwrap().len(), 1);
    }
}
