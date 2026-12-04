//! MCP stdio transport: newline-delimited JSON-RPC 2.0 on stdin/stdout.
//!
//! Requests are handled concurrently (a `wait_for_turn` may block for
//! minutes while the client keeps pinging); responses are serialized through
//! one writer task so frames never interleave. Notifications from the client
//! (`notifications/initialized`, `notifications/cancelled`) are accepted and
//! ignored — there is no server-side state to initialize or cancel.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::tools::Tools;
use crate::tools::tool_catalog::{ToolCatalogProfile, tool_visible, worker_catalog};

/// Protocol revisions this server knows. The client's requested revision
/// is echoed when it is one of these; otherwise the newest is offered and
/// the client decides whether to continue (per the MCP handshake rules).
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const LATEST_PROTOCOL: &str = "2025-11-25";

/// Claude Code truncates MCP server instructions at about 2000 characters, so
/// this text must stay under 1900 characters (checked by a test) with the
/// guidance every agent needs first. Detail that does not fit belongs in the
/// tool descriptions (`tools.rs`).
const INSTRUCTIONS: &str = "\
Mast runs coding agents in Space chats.\n\
If you hit a bug, a failed tool call, or need a workaround, report it with `report_friction`.\n\
\n\
Worktrees: after `git worktree add` or resuming a worktree for \
this chat, call `bind_chat_worktree` with its absolute top-level \
path.\n\
\n\
Blocked decisions: if your chat has a work item \
(`work_outline_read_current`) and is blocked on a decision, approval, or \
missing information from the user, call \
`work_outline_create_user_action_request` (one-line question, context in \
`detail`, a `dedupeKey` per topic; optional `kind`, `links`, `facts`) as well \
as asking in chat; resolve it \
with `work_outline_resolve_user_action_request` once answered. Use built-in questions for small clarifications.\n\
\n\
Planning artifacts: publish plans, docs and mockups you want the user to \
review with `artifact_publish`, linking the returned \
`mast-artifact:<id>` URL, never a path. Under a work item, call \
`artifact_get_plan` at chat start. After changing a visual artifact run \
`artifact_render_check` and fix what it reports.\n\
\n\
Chats: reference by id, unique prefix, or exact title; `whoami` is yours. `send_message` with `wait: true` (or `wait_for_turn` later) returns \
the reply once that turn finishes; answer an `awaitingInput` chat with \
`respond_to_input`.\n\
\n\
Work Outline tools (`work_outline_*`) manage your item and descendants. Mutations and `create_chat` take an optional idempotency key (derived per \
turn when omitted).\n\
\n\
Coordinating: `create_chat` with `workItemId` (your item or a descendant) \
and a `prompt` runs work. Workers can use `report_to_parent`; use \
`wait_for_turn` / `read_chat` or `work_outline_read_subtree` for requests. Workers can raise a `kind: handoff` request when ready; archive finished workers (`archivable: true`).\n\
\n\
Admin (user-granted only): `work_outline_admin` batches Space-wide outline \
changes; bulk ones need the user's approval first.";

const WORKER_INSTRUCTIONS: &str = mast_proto::context_slice::WORKER_ROLE_PROMPT;
const VERIFIER_INSTRUCTIONS: &str = mast_proto::context_slice::VERIFIER_ROLE_PROMPT;

/// The server instructions for a role: Workers and Verifiers get a text that
/// names only tools in their catalog.
fn instructions_for(role: Option<mast_proto::AgentRoleProfile>) -> &'static str {
    if worker_catalog(role) {
        WORKER_INSTRUCTIONS
    } else if role == Some(mast_proto::AgentRoleProfile::Verifier) {
        VERIFIER_INSTRUCTIONS
    } else {
        INSTRUCTIONS
    }
}

fn profile_from_env() -> ToolCatalogProfile {
    match std::env::var("MAST_MCP_CATALOG").as_deref() {
        Ok("compact") => ToolCatalogProfile::Compact,
        _ => ToolCatalogProfile::Full,
    }
}

const CATALOG_UNAVAILABLE: i64 = -32000;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// Serve MCP on this process's stdin/stdout until stdin closes.
pub async fn serve_stdio(tools: Arc<Tools>) -> anyhow::Result<()> {
    let profile = profile_from_env();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout.write_all(line.as_bytes()).await.is_err()
                || stdout.write_all(b"\n").await.is_err()
                || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                let _ = out_tx
                    .send(
                        error_response(Value::Null, PARSE_ERROR, &format!("parse error: {err}"))
                            .to_string(),
                    )
                    .await;
                continue;
            }
        };
        let Some(response) = route(&tools, profile, message, &out_tx) else {
            continue;
        };
        let _ = out_tx.send(response.to_string()).await;
    }
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

/// Classify one inbound message. Requests are answered asynchronously via
/// `out`; an immediate `Some` is a synchronous error reply.
fn route(
    tools: &Arc<Tools>,
    profile: ToolCatalogProfile,
    message: Value,
    out: &mpsc::Sender<String>,
) -> Option<Value> {
    let Some(object) = message.as_object() else {
        return Some(error_response(
            Value::Null,
            INVALID_REQUEST,
            "expected a JSON-RPC object",
        ));
    };
    let id = object.get("id").cloned();
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match (id, method) {
        (Some(id), Some(method)) => {
            let tools = tools.clone();
            let out = out.clone();
            tokio::spawn(async move {
                let response =
                    handle_request_with_catalog(&tools, profile, id, &method, params).await;
                let _ = out.send(response.to_string()).await;
            });
            None
        }
        (None, Some(method)) => {
            tracing::debug!(method, "mcp: notification");
            None
        }
        // A response to a server-initiated request: we never send any.
        (Some(_), None) => None,
        (None, None) => Some(error_response(
            Value::Null,
            INVALID_REQUEST,
            "missing method",
        )),
    }
}

/// Answer one request. Public for tests and for embedding the dispatcher
/// behind another transport.
#[cfg_attr(not(test), allow(dead_code))] // only the tests call it in this binary
pub async fn handle_request(tools: &Tools, id: Value, method: &str, params: Value) -> Value {
    handle_request_with_catalog(tools, ToolCatalogProfile::Full, id, method, params).await
}

async fn handle_request_with_catalog(
    tools: &Tools,
    profile: ToolCatalogProfile,
    id: Value,
    method: &str,
    params: Value,
) -> Value {
    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(LATEST_PROTOCOL);
            let version = if PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                LATEST_PROTOCOL
            };
            // Only the instructions text depends on the role here, so a failed lookup falls
            // back to the default role. `tools/list` and `tools/call` below return an error
            // instead, because they would otherwise expose or run the wrong catalog.
            let role = tools.catalog_role().await.unwrap_or_default();
            ok_response(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "mast",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": instructions_for(role),
                }),
            )
        }
        "ping" => ok_response(id, json!({})),
        "tools/list" => {
            let Ok(role) = tools.catalog_role().await else {
                return error_response(
                    id,
                    CATALOG_UNAVAILABLE,
                    "Could not authenticate tool catalog",
                );
            };
            let mut definitions = tools.list();
            definitions.retain(|tool| tool_visible(role, tool.name));
            let profile = if matches!(role, Some(mast_proto::AgentRoleProfile::Worker | mast_proto::AgentRoleProfile::Verifier)) {
                ToolCatalogProfile::Compact
            } else {
                profile
            };
            for tool in &mut definitions {
                profile.shape(tool);
                // A Verifier reads on this device only: `call_normalized` refuses its `peer`.
                if role == Some(mast_proto::AgentRoleProfile::Verifier)
                    && let Some(properties) = tool.input_schema.get_mut("properties").and_then(Value::as_object_mut)
                {
                    properties.remove("peer");
                }
            }
            ok_response(id, json!({ "tools": definitions }))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return error_response(id, INVALID_PARAMS, "tools/call needs a tool name");
            };
            let Ok(role) = tools.catalog_role().await else {
                return error_response(
                    id,
                    CATALOG_UNAVAILABLE,
                    "Could not authenticate tool catalog",
                );
            };
            if !tool_visible(role, name) || !tools.has(name) {
                return error_response(id, INVALID_PARAMS, &format!("unknown tool: {name}"));
            }
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools.call_with_content(name, arguments).await {
                Ok((value, extra)) => {
                    let mut content = vec![json!({ "type": "text", "text": pretty(&value) })];
                    content.extend(extra);
                    ok_response(
                        id,
                        json!({
                            "content": content,
                            "structuredContent": wrap_structured(value),
                            "isError": false,
                        }),
                    )
                }
                Err(message) => ok_response(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": message }],
                        "isError": true,
                    }),
                ),
            }
        }
        // Optional capabilities we do not advertise; answer empty rather
        // than erroring so permissive clients do not log noise.
        "resources/list" => ok_response(id, json!({ "resources": [] })),
        "prompts/list" => ok_response(id, json!({ "prompts": [] })),
        other => error_response(id, METHOD_NOT_FOUND, &format!("unknown method: {other}")),
    }
}

/// `structuredContent` must be an object; arrays and scalars are wrapped.
fn wrap_structured(value: Value) -> Value {
    if value.is_object() {
        value
    } else {
        json!({ "result": value })
    }
}

fn pretty(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

#[cfg(test)]
mod instructions_tests {
    use super::{INSTRUCTIONS, VERIFIER_INSTRUCTIONS, WORKER_INSTRUCTIONS, instructions_for};

    /// Claude Code cuts MCP instructions at about 2000 characters.
    const BUDGET: usize = 1900;

    #[test]
    fn instructions_fit_the_truncation_budget() {
        assert!(WORKER_INSTRUCTIONS.chars().count() <= BUDGET);
        assert!(VERIFIER_INSTRUCTIONS.chars().count() <= BUDGET);
        let chars = INSTRUCTIONS.chars().count();
        assert!(
            chars <= BUDGET,
            "INSTRUCTIONS is {chars} characters; budget {BUDGET}"
        );
    }

    #[test]
    fn verifiers_and_workers_get_their_own_instructions() {
        use mast_proto::AgentRoleProfile;
        assert_eq!(instructions_for(Some(AgentRoleProfile::Verifier)), VERIFIER_INSTRUCTIONS);
        assert_eq!(instructions_for(Some(AgentRoleProfile::Worker)), WORKER_INSTRUCTIONS);
        assert_eq!(instructions_for(Some(AgentRoleProfile::Manager)), INSTRUCTIONS);
        assert_eq!(instructions_for(None), INSTRUCTIONS);
    }

    #[test]
    fn instructions_keep_every_guidance_area() {
        for phrase in [
            "bind_chat_worktree",
            "git worktree add",
            "work_outline_create_user_action_request",
            "work_outline_resolve_user_action_request",
            "create_chat",
            "send_message",
            "wait_for_turn",
            "work_outline_read_subtree",
            "artifact_publish",
            "artifact_get_plan",
            "artifact_render_check",
            "idempotency",
        ] {
            assert!(INSTRUCTIONS.contains(phrase), "missing `{phrase}`");
        }
    }

    #[test]
    fn worktree_guidance_survives_truncation() {
        let head: String = INSTRUCTIONS.chars().take(BUDGET).collect();
        let sentence = head
            .find("`bind_chat_worktree`")
            .expect("bind_chat_worktree in the first 1900 characters");
        assert!(head.find("git worktree add").unwrap() < sentence);
        // Blocked decisions and planning artifacts also come before the cut.
        for phrase in [
            "work_outline_create_user_action_request",
            "artifact_publish",
        ] {
            assert!(
                head.contains(phrase),
                "`{phrase}` must be inside the first {BUDGET} characters"
            );
        }
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use crate::mast::Mast;

    use mast_proto::{AgentRoleProfile, agent_tools::AUTHENTICATE_METHOD};
    use mast_rpc::{RpcError, RpcReply, RpcService, memory_client};
    use std::sync::Mutex;

    #[derive(Default)]
    struct CatalogEngine {
        role: Mutex<Option<AgentRoleProfile>>,
    }

    #[async_trait::async_trait]
    impl RpcService for CatalogEngine {
        async fn handle(&self, method: &str, _params: Value) -> Result<RpcReply, RpcError> {
            match method {
                AUTHENTICATE_METHOD => Ok(RpcReply::Value(json!({
                    "chatId": "child", "runId": "run", "spaceId": "space", "deviceId": "device",
                    "catalogRole": *self.role.lock().unwrap(),
                }))),
                mast_proto::agent_tools::TOOL_CALL_METHOD => {
                    Ok(RpcReply::Value(json!({"forwarded": true})))
                }
                _ => panic!("unexpected method {method}"),
            }
        }
    }

    fn agent_tools(engine: Arc<CatalogEngine>) -> Tools {
        Tools::new(Arc::new(Mast::with_client(
            memory_client(engine),
            Some("fixture-token".into()),
        )))
    }

    fn assert_portable(schema: &Value) {
        for unsupported in ["anyOf", "oneOf", "allOf", "const"] {
            assert!(schema.get(unsupported).is_none(), "{schema}");
        }
        assert!(!schema["type"].is_array(), "{schema}");
        if let Some(properties) = schema["properties"].as_object() {
            for field in properties.values() {
                assert_portable(field);
            }
        }
        if let Some(items) = schema.get("items") {
            assert!(items["type"].is_string(), "{schema}");
            assert_portable(items);
        }
    }

    #[tokio::test]
    async fn compact_catalog_schemas_fit_and_use_portable_constructs() {
        let tools = agent_tools(Arc::new(CatalogEngine::default()));
        // Include management and peer-only schemas in the budget.
        let mut definitions = tools.list();
        definitions.extend(crate::tools::tool_catalog::peer_catalog());
        for mut tool in definitions {
            ToolCatalogProfile::Compact.shape(&mut tool);
            let schema = &tool.input_schema;
            let bytes = schema.to_string().len();
            assert!(bytes < 1400, "{}: {bytes} bytes", tool.name);
            assert_eq!(schema["type"], "object", "{}", tool.name);
            assert_portable(schema);
        }
    }

    /// C09: the compact schema drops field descriptions and `anyOf`, so the
    /// description itself must name every required field and alternative.
    #[tokio::test]
    async fn compact_descriptions_name_every_required_field() {
        let tools = agent_tools(Arc::new(CatalogEngine::default()));
        let mut definitions = tools.list();
        definitions.extend(crate::tools::tool_catalog::peer_catalog());
        for mut tool in definitions {
            let alternatives: Vec<String> = tool.input_schema["anyOf"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|alternative| alternative["required"].as_array().cloned().unwrap_or_default())
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect();
            ToolCatalogProfile::Compact.shape(&mut tool);
            let required = tool.input_schema["required"].as_array().cloned().unwrap_or_default();
            for name in required.iter().filter_map(Value::as_str).map(str::to_owned).chain(alternatives) {
                assert!(
                    tool.description.contains(&name),
                    "{}: compact description does not name required {name}: {}",
                    tool.name,
                    tool.description
                );
            }
        }
        // The Full profile keeps descriptions as written.
        let mut publish = tools
            .list()
            .into_iter()
            .find(|tool| tool.name == "artifact_publish")
            .expect("artifact_publish is listed");
        publish.description = "Publish a file.";
        ToolCatalogProfile::Full.shape(&mut publish);
        assert_eq!(publish.description, "Publish a file.");
    }

    #[tokio::test]
    async fn role_catalogs_fit_their_token_budgets() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        // The budgets grew from 4_000 and 2_500 with the approved-build verdict tool, which a
        // reviewer needs (Worker measured 4_049 and Verifier 2_565 with it). The Worker budget grew
        // again to 4_150 for the plan inheritance and watchGlobs text (4_109 after trimming it).
        for (role, budget) in [(AgentRoleProfile::Worker, 4_150), (AgentRoleProfile::Verifier, 2_600)] {
            *engine.role.lock().unwrap() = Some(role);
            for profile in [ToolCatalogProfile::Full, ToolCatalogProfile::Compact] {
                let reply = handle_request_with_catalog(&tools, profile, json!(1), "tools/list", json!({})).await;
                let catalog = reply["result"]["tools"].as_array().expect("tools/list succeeded");
                let estimate = mast_proto::standing_role::approx_tokens(&serde_json::to_string(catalog).unwrap());
                assert!(estimate <= budget, "{role:?}: estimated {estimate} tokens, budget {budget}");
            }
        }
    }

    #[tokio::test]
    async fn the_create_chat_role_argument_is_one_short_line_and_the_verifier_cannot_create_chats() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        for role in [Some(AgentRoleProfile::Manager), None] {
            *engine.role.lock().unwrap() = role;
            let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/list", json!({})).await;
            let listed = reply["result"]["tools"].as_array().unwrap();
            let create = listed.iter().find(|tool| tool["name"] == "create_chat").expect("create_chat is listed");
            let property = &create["inputSchema"]["properties"]["role"];
            assert_eq!(property["enum"], json!(["verifier", "reviewer"]), "{role:?}");
            assert!(property["description"].as_str().unwrap().len() <= 100, "{role:?}");
            let cost = mast_proto::standing_role::approx_tokens(&property.to_string());
            assert!(cost <= 60, "{role:?}: the role argument costs {cost} tokens");
        }
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Verifier);
        let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/list", json!({})).await;
        assert!(reply["result"]["tools"].as_array().unwrap().iter().all(|tool| tool["name"] != "create_chat"));
    }

    #[tokio::test]
    async fn the_agents_import_worker_lists_only_import_propose_and_reaches_the_engine() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::AgentsImport);
        for profile in [ToolCatalogProfile::Full, ToolCatalogProfile::Compact] {
            let reply = handle_request_with_catalog(&tools, profile, json!(1), "tools/list", json!({})).await;
            let names: Vec<&str> =
                reply["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
            assert_eq!(names, vec!["import_propose"]);
        }
        let params = json!({"name": "import_propose", "arguments": {"idempotencyKey": "k", "path": "/p",
            "startLine": 1, "endLine": 1, "contentHash": "h", "target": "directive", "text": "t"}});
        let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/call", params).await;
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        assert!(reply.to_string().contains("forwarded"), "the call reaches the engine: {reply}");
        // No other role lists it.
        for role in [None, Some(AgentRoleProfile::Worker), Some(AgentRoleProfile::Manager)] {
            *engine.role.lock().unwrap() = role;
            let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/list", json!({})).await;
            assert!(reply["result"]["tools"].as_array().unwrap().iter().all(|t| t["name"] != "import_propose"), "{role:?}");
        }
    }

    #[tokio::test]
    async fn only_a_verifier_loses_the_peer_argument() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        let has_peer = |catalog: &Value, tool: &str| {
            let found = catalog.as_array().unwrap().iter().find(|t| t["name"] == tool);
            found.is_some_and(|t| t["inputSchema"]["properties"].get("peer").is_some())
        };
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Verifier);
        let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/list", json!({})).await;
        let verifier = &reply["result"]["tools"];
        assert!(!verifier.as_array().unwrap().is_empty());
        assert!(verifier.as_array().unwrap().iter().all(|tool| tool["inputSchema"]["properties"].get("peer").is_none()));
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Worker);
        let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/list", json!({})).await;
        assert!(has_peer(&reply["result"]["tools"], "get_chat"));
    }

    /// Item orchestration comes with the Coordinator role, not the Worker
    /// list: a Coordinator runs its items' chats (and reads and moves branches
    /// on a paired device) through its own `mast-agent` server, while a Worker
    /// (whatever its item holds) keeps the lean list.
    #[tokio::test]
    async fn only_the_coordinator_catalog_carries_item_orchestration() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        let orchestration = ["create_chat", "archive_chat", "list_chats", "interrupt_chat", "wait_for_turn",
            "work_outline_read_subtree", "list_friction", "peer_fetch_branch", "peer_push_branch"];
        for (role, granted) in [(AgentRoleProfile::Worker, false), (AgentRoleProfile::Coordinator, true)] {
            *engine.role.lock().unwrap() = Some(role);
            let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/list", json!({})).await;
            let listed = reply["result"]["tools"].as_array().unwrap();
            let find = |name: &str| listed.iter().find(|tool| tool["name"] == name);
            for name in orchestration {
                assert_eq!(find(name).is_some(), granted, "{name} for {role:?}");
            }
            // Peer reads go through the `peer` argument for both.
            assert!(find("read_chat").unwrap()["inputSchema"]["properties"].get("peer").is_some(), "{role:?}");
            if granted {
                assert!(find("list_chats").unwrap()["inputSchema"]["properties"].get("peer").is_some());
            }
            // Nobody below a Manager gets the Space-wide admin tools.
            assert!(find("work_outline_admin").is_none() && find("mast_manage").is_none(), "{role:?}");
            let call = json!({"name": "work_outline_read_subtree", "arguments": {}});
            let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/call", call).await;
            let unknown = reply["error"]["message"].as_str().is_some_and(|m| m.contains("unknown tool"));
            assert_eq!(unknown, !granted, "{role:?}: {reply}");
        }
    }

    #[tokio::test]
    async fn a_verifier_cannot_route_a_call_to_a_peer() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Verifier);
        let params = json!({"name": "get_chat", "arguments": {"chatId": "child", "peer": "fedora"}});
        let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Full, json!(1), "tools/call", params).await;
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Verifier") && text.contains("`peer`"), "{text}");
    }

    #[tokio::test]
    async fn build_tool_schemas_stay_small() {
        let tools = agent_tools(Arc::new(CatalogEngine::default()));
        for tool in tools.list().into_iter().filter(|t| t.name.starts_with("build_")) {
            let bytes = json!({"name":tool.name,"description":tool.description,"inputSchema":tool.input_schema}).to_string().len();
            assert!(bytes < 600, "{}: {bytes} bytes", tool.name);
        }
    }

    #[tokio::test]
    async fn compact_worker_catalog_keeps_the_final_handback_contract() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Worker);
        let reply = handle_request_with_catalog(&tools, ToolCatalogProfile::Compact, json!(1), "tools/list", json!({})).await;
        let listed = reply["result"]["tools"].as_array().unwrap();
        let report = listed.iter().find(|tool| tool["name"] == "report_to_parent").expect("report_to_parent is listed");
        assert_eq!(
            report["inputSchema"]["properties"]["finalHandback"]["required"],
            json!(["assignmentGeneration", "idempotencyKey"])
        );
    }

    #[tokio::test]
    async fn worker_catalog_keeps_contracts_and_refreshes_roles_on_list_and_call() {
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        let profile = ToolCatalogProfile::Full;
        let request =
            |method, params| handle_request_with_catalog(&tools, profile, json!(1), method, params);
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Worker);
        let init = request("initialize", json!({})).await;
        let instructions = init["result"]["instructions"].as_str().unwrap();
        assert!(instructions.chars().count() <= 1900);
        for phrase in [
            "git worktree add",
            "bind_chat_worktree",
            "idempotency key",
            "report_to_parent",
            "at most 5 lines",
        ] {
            assert!(instructions.contains(phrase), "missing {phrase}");
        }
        let response = request("tools/list", json!({})).await;
        let listed = response["result"]["tools"].as_array().unwrap();
        let mut names: Vec<_> = listed.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
        names.sort_unstable();
        let mut expected = mast_proto::context_slice::WORKER_TOOL_NAMES;
        expected.sort_unstable();
        assert_eq!(names.as_slice(), expected.as_slice());
        let bind = listed
            .iter()
            .find(|tool| tool["name"] == "bind_chat_worktree")
            .unwrap();
        assert_eq!(bind["inputSchema"]["required"], json!(["path"]));
        let report = listed
            .iter()
            .find(|tool| tool["name"] == "report_to_parent")
            .unwrap();
        assert!(
            report["description"]
                .as_str()
                .unwrap()
                .contains("at most 5 lines")
        );
        assert_eq!(
            report["inputSchema"]["properties"]["finalHandback"]["required"],
            json!(["assignmentGeneration", "idempotencyKey"])
        );

        let call = || request("tools/call", json!({"name": "work_outline_set_status"}));
        assert_eq!(call().await["error"]["code"], INVALID_PARAMS);
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Lead);
        // Promotion takes effect even before another tools/list.
        assert_eq!(
            call().await["result"]["structuredContent"]["forwarded"],
            true
        );
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Worker);
        assert_eq!(call().await["error"]["code"], INVALID_PARAMS);

        for role in [
            None,
            Some(AgentRoleProfile::Admin),
            Some(AgentRoleProfile::SpaceManager),
        ] {
            *engine.role.lock().unwrap() = role;
            let response = request("tools/list", json!({})).await;
            let listed = response["result"]["tools"].as_array().unwrap();
            for name in [
                "create_chat",
                "wait_for_turn",
                "work_outline_set_status",
                "review_publish",
                "review_get",
                "work_outline_admin",
            ] {
                assert!(
                    listed.iter().any(|tool| tool["name"] == name),
                    "{role:?} lost {name}"
                );
            }
        }
        *engine.role.lock().unwrap() = Some(AgentRoleProfile::Verifier);
        let response = request("tools/list", json!({})).await;
        let listed = response["result"]["tools"].as_array().unwrap();
        assert_eq!(listed.len(), mast_proto::context_slice::VERIFIER_TOOL_NAMES.len());
        assert!(!listed.iter().any(|tool| tool["name"] == "create_chat"));
        assert!(listed.iter().any(|tool| tool["name"] == "build_log"));
    }

    #[tokio::test]
    async fn context_read_slice_is_for_workers_and_verifiers_and_stays_compact() {
        use AgentRoleProfile::*;
        for (role, visible) in [
            (None, true),
            (Some(Worker), true),
            (Some(Verifier), true),
            (Some(Admin), false),
            (Some(SpaceManager), false),
            (Some(Lead), false),
            (Some(Manager), false),
        ] {
            assert_eq!(tool_visible(role, "context_read_slice"), visible, "{role:?}");
        }
        let tools = Tools::new(Arc::new(Mast::with_client(
            memory_client(Arc::new(CatalogEngine::default())),
            Some("fixture-token".into()),
        )));
        let tool = tools
            .list()
            .into_iter()
            .find(|tool| tool.name == "context_read_slice")
            .expect("context_read_slice is listed");
        let bytes = json!({
            "name": tool.name, "description": tool.description, "inputSchema": tool.input_schema,
        })
        .to_string()
        .len();
        assert!(bytes < 550, "{bytes} bytes");
    }

    #[tokio::test]
    async fn directive_tools_are_in_role_catalogs_but_not_the_verifiers() {
        use AgentRoleProfile::*;
        for name in mast_proto::agent_tools::tools::DIRECTIVES {
            // Workers only propose; the Worker catalog has a token budget.
            let worker = name == mast_proto::agent_tools::tools::DIRECTIVE_PROPOSE;
            for (role, visible) in [
                (None, true),
                (Some(Worker), worker),
                (Some(Lead), true),
                (Some(Manager), true),
                (Some(Admin), true),
                (Some(Verifier), false),
            ] {
                assert_eq!(tool_visible(role, name), visible, "{name} for {role:?}");
            }
        }
        // T15: every role reads the lifetime (R11): the tool for Workers,
        // Verifiers, Leads, Managers and Coordinators, `directive_list` for
        // the plain and Admin catalogs (Antigravity budget). Only a Manager
        // or Coordinator sets it (D3).
        let get = mast_proto::agent_tools::tools::DIRECTIVE_LIFETIME_GET;
        let set = mast_proto::agent_tools::tools::DIRECTIVE_LIFETIME_SET;
        for (role, get_visible, set_visible) in [
            (None, false, false),
            (Some(Worker), true, false),
            (Some(Lead), true, false),
            (Some(Manager), true, true),
            (Some(Coordinator), true, true),
            (Some(Admin), false, false),
            (Some(Verifier), true, false),
        ] {
            assert_eq!(tool_visible(role, get), get_visible, "{get} for {role:?}");
            assert_eq!(tool_visible(role, set), set_visible, "{set} for {role:?}");
        }
        // T16: only a Manager routes directives; the plain catalog is at budget.
        let route = mast_proto::agent_tools::tools::DIRECTIVE_ROUTE_PROPOSE;
        for (role, visible) in [
            (None, false),
            (Some(Worker), false),
            (Some(Lead), false),
            (Some(Manager), true),
            (Some(Admin), false),
            (Some(Verifier), false),
        ] {
            assert_eq!(tool_visible(role, route), visible, "{route} for {role:?}");
        }
        // The Verifier catalog is unchanged by the ledger. It gains only the reviewer's verdict tool.
        assert_eq!(mast_proto::context_slice::VERIFIER_TOOL_NAMES.len(), 19);
        assert!(mast_proto::context_slice::VERIFIER_TOOL_NAMES.contains(&mast_proto::agent_tools::tools::APPROVED_BUILD_VERDICT));
        assert!(!mast_proto::context_slice::VERIFIER_TOOL_NAMES.contains(&mast_proto::agent_tools::tools::APPROVED_BUILD_CONTROL));
        let tools = Tools::new(Arc::new(Mast::with_client(
            memory_client(Arc::new(CatalogEngine::default())),
            Some("fixture-token".into()),
        )));
        for tool in tools.list().into_iter().filter(|t| mast_proto::agent_tools::tools::DIRECTIVES.contains(&t.name)) {
            assert!(tool.description.len() <= 200, "{} description grew", tool.name);
        }
    }

    #[tokio::test]
    async fn approved_build_tools_are_visible_to_the_roles_that_use_them() {
        use AgentRoleProfile::*;
        let verdict = mast_proto::agent_tools::tools::APPROVED_BUILD_VERDICT;
        let control = mast_proto::agent_tools::tools::APPROVED_BUILD_CONTROL;
        // A reviewer has the Worker or the Verifier profile; the engine's dispatch binding is what
        // refuses everyone else. The control tool is the Manager's and in neither list.
        for (role, verdict_visible, control_visible) in [
            (None, true, true),
            (Some(Worker), true, false),
            (Some(Verifier), true, false),
            (Some(Lead), true, true),
            (Some(Manager), true, true),
        ] {
            assert_eq!(tool_visible(role, verdict), verdict_visible, "{verdict} for {role:?}");
            assert_eq!(tool_visible(role, control), control_visible, "{control} for {role:?}");
        }
        let tools = Tools::new(Arc::new(Mast::with_client(
            memory_client(Arc::new(CatalogEngine::default())),
            Some("fixture-token".into()),
        )));
        for tool in tools.list().into_iter().filter(|t| mast_proto::agent_tools::tools::APPROVED_BUILDS.contains(&t.name)) {
            assert!(tool.description.len() <= 200, "{} description grew", tool.name);
        }
    }

    #[test]
    fn swap_worker_is_visible_only_to_coordinators_and_costs_no_worker_budget() {
        use AgentRoleProfile::*;
        for (role, visible) in [
            (None, false),
            (Some(Worker), false),
            (Some(Verifier), false),
            (Some(Admin), false),
            (Some(SpaceManager), false),
            (Some(Lead), true),
            (Some(Manager), true),
        ] {
            assert_eq!(tool_visible(role, "swap_worker"), visible, "{role:?}");
        }
        // The budgeted catalogs are explicit lists; the tool is in neither.
        assert!(!mast_proto::context_slice::WORKER_TOOL_NAMES.contains(&"swap_worker"));
        assert!(!mast_proto::context_slice::VERIFIER_TOOL_NAMES.contains(&"swap_worker"));
    }

    #[test]
    fn quota_status_is_visible_only_to_coordinators() {
        use AgentRoleProfile::*;
        for (role, visible) in [
            (None, false),
            (Some(Worker), false),
            (Some(Verifier), false),
            (Some(Admin), false),
            (Some(SpaceManager), false),
            (Some(Lead), true),
            (Some(Manager), true),
        ] {
            assert_eq!(tool_visible(role, "quota_status"), visible, "{role:?}");
        }
    }

    #[tokio::test]
    async fn antigravity_compact_catalog_matches_claude_codex_tools_and_fits_total_budget() {
        use AgentRoleProfile::*;
        let engine = Arc::new(CatalogEngine::default());
        let tools = agent_tools(engine.clone());
        // Antigravity (`agy` 1.5.21) silently drops the largest MCP tools when
        // the total serialized tool-declaration payload approaches ~38-39 KB.
        // Every role's compact catalog must stay comfortably below that ceiling
        // while exposing the exact same tool names as Claude Code and Codex.
        // 33.5 KB since the compact descriptions name their required fields (C09).
        const ANTIGRAVITY_TOTAL_BUDGET_BYTES: usize = 33_500;
        const PER_TOOL_BUDGET_BYTES: usize = 1_200;

        let roles: [(Option<AgentRoleProfile>, &[&str]); 6] = [
            (
                None,
                &[
                    "report_to_parent",
                    "create_chat",
                    "artifact_publish",
                    "review_publish",
                    "bind_chat_worktree",
                    "work_outline_read_current",
                    "work_outline_read_subtree",
                    "work_outline_create_user_action_request",
                    "hand_off_orchestrator",
                ],
            ),
            (
                Some(Worker),
                &[
                    "report_to_parent",
                    "artifact_publish",
                    "review_publish",
                    "bind_chat_worktree",
                    "work_outline_read_current",
                    "work_outline_create_user_action_request",
                    "approved_build_verdict",
                ],
            ),
            (
                Some(Verifier),
                &[
                    "report_to_parent",
                    "review_publish",
                    "review_get",
                    "approved_build_verdict",
                    "work_outline_read_current",
                    "artifact_get_plan",
                    "bind_chat_worktree",
                ],
            ),
            (
                Some(Lead),
                &[
                    "create_chat",
                    "send_message",
                    "read_chat",
                    "wait_for_turn",
                    "report_to_parent",
                    "work_outline_read_subtree",
                    "work_outline_create_child",
                    "hand_off_orchestrator",
                    "swap_worker",
                    "quota_status",
                    "artifact_publish",
                ],
            ),
            (
                Some(Manager),
                &[
                    "create_chat",
                    "send_message",
                    "read_chat",
                    "wait_for_turn",
                    "work_outline_read_subtree",
                    "work_queue_set",
                    "hand_off_orchestrator",
                    "swap_worker",
                    "quota_status",
                    "artifact_publish",
                    "briefing_read",
                ],
            ),
            (
                Some(Admin),
                &[
                    "create_chat",
                    "report_to_parent",
                    "work_outline_admin",
                    "work_outline_read_subtree",
                    "work_queue_set",
                    "artifact_publish",
                ],
            ),
        ];

        for (role, required_tools) in roles {
            *engine.role.lock().unwrap() = role;
            let full = handle_request_with_catalog(
                &tools,
                ToolCatalogProfile::Full,
                json!(1),
                "tools/list",
                json!({}),
            )
            .await;
            let compact = handle_request_with_catalog(
                &tools,
                ToolCatalogProfile::Compact,
                json!(1),
                "tools/list",
                json!({}),
            )
            .await;
            let full_tools = full["result"]["tools"].as_array().unwrap();
            let compact_tools = compact["result"]["tools"].as_array().unwrap();
            let full_names: Vec<&str> = full_tools
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            let compact_names: Vec<&str> = compact_tools
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert_eq!(
                compact_names, full_names,
                "{role:?}: Antigravity compact catalog must expose identical tool names to Claude/Codex"
            );
            for expected in required_tools {
                assert!(
                    compact_names.contains(expected),
                    "{role:?}: missing required orchestration tool {expected}"
                );
            }
            for tool in compact_tools {
                let bytes = tool.to_string().len();
                assert!(
                    bytes <= PER_TOOL_BUDGET_BYTES,
                    "{role:?} tool {}: {bytes} bytes exceeds per-tool budget {PER_TOOL_BUDGET_BYTES}",
                    tool["name"]
                );
            }
            let total_bytes = serde_json::to_string(compact_tools).unwrap().len();
            assert!(
                total_bytes <= ANTIGRAVITY_TOTAL_BUDGET_BYTES,
                "{role:?}: total compact catalog {total_bytes} bytes exceeds Antigravity budget {ANTIGRAVITY_TOTAL_BUDGET_BYTES}"
            );
        }
    }
}
