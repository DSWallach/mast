use mast_proto::{AgentRoleProfile, agent_tools::tools as agent_tool_names};
use serde_json::{Value, json};

use super::ToolDef;

fn chat_key_schema(extra: Value) -> Value {
    let mut properties = json!({
        "chat": {
            "type": "string",
            "description": "Chat id, unique id prefix, or exact title."
        }
    });
    if let (Some(base), Some(more)) = (properties.as_object_mut(), extra.as_object()) {
        for (k, v) in more {
            base.insert(k.clone(), v.clone());
        }
    }
    json!({ "type": "object", "properties": properties, "required": ["chat"] })
}

pub(super) fn catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: agent_tool_names::MCP_ONLY[0],
            description: "Which chat and device this server speaks for, plus the engine's workspace mode. Call this first when you need to know your own chat id.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[1],
            description: "Devices in this workspace (the local engine's device is flagged). Chats and Spaces are hosted on a device.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[2],
            description: "Spaces: folders on a device. Each chat belongs to one Space, which fixes its host device and working directory. The project field identifies a Space.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[3],
            description: "Agent harnesses (claude-code, codex, cursor, …) and whether each is available on this device.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[4],
            description: "Models a harness offers on this device. Model ids are harness-specific strings; pass one to create_chat.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "harness": { "type": "string", "description": "Harness id, e.g. claude-code or codex." }
                },
                "required": ["harness"]
            }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[5],
            description: "Chats with their Space, host device, harness, model (the model that actually ran when the harness reported it: see modelIsActual, actualModel, configuredModel), live status, and last activity. Newest activity first. Each url is an internal Mast session link: use [session title](url) in replies so the user can click to open the session.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Space id, path, or name. Defaults to the caller’s Space." },
                    "all_projects": { "type": "boolean", "default": false, "description": "List all reachable Spaces if project is omitted." },
                    "device": { "type": "string", "description": "Only chats hosted on this device (id or name)." },
                    "include_archived": { "type": "boolean", "default": false },
                    "parent": { "type": "string", "description": "Only chats created by this chat (id, prefix, or title) — e.g. your own id to list the chats you spawned." },
                    "workers": { "type": "boolean", "default": false, "description": "Also list the workers in your project scope (orchestrators)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 }
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[6],
            description: "One chat's metadata, live status, any question blocking its agent, and `heldUpdates` (worker updates not yet delivered). Link it in replies as [session title](url).",
            input_schema: chat_key_schema(json!({})),
        },
        ToolDef {
            name: "hand_off_orchestrator",
            description: "Start a successor on this work item with your sandbox (or, with sourceChat, for one of your stalled chats with that chat's own sandbox); harness and model default to yours. Transfer workers and wakes. Supply a summary and a stable idempotency key. The first message includes the workers and their open Required Actions. Your turn ends before the successor starts and you can make no further calls: hand off last.",
            input_schema: json!({"type":"object", "properties": {
                "summary": {"type":"string", "description":"Context and next steps for the successor."},
                "harness": {"type":"string", "description":"Successor harness id (see list_harnesses)."},
                "model": {"type":"string", "description":"Successor model id (see list_models for the chosen harness)."},
                "reasoning": {"type":"string", "description":"Reasoning level supported by the chosen model."},
                "sourceChat": {"type":"string", "description":"Hand off this chat instead of yourself: a chat you created, or one on an item in your subtree or project, such as a worker stopped at its usage limit. The successor takes that chat's work item, configuration and permissions (never yours), and the stalled chat is archived once the successor starts. Not for Manager or assistant chats."},
                "contextWindow": {"type":["string","integer"], "description":"Context window for the successor, one of the choices list_models shows for the model (Codex: \"default\" or a token count; Claude: default, 200k, 250k, 500k, 750k or 1m). Omit it to keep your own window."},
                "modelOptions": {"type":"object", "description":"Other model options for the successor, as the hand-off dialog sends them. Explicit picks win over your own options."},
                "autoApprove": {"type":"boolean", "description":"Start the successor on Auto; you (and sourceChat) must be on Auto."},
                "idempotencyKey": {"type":"string", "description":"Stable key for this hand-off; reuse on retry."}
            }, "required":["summary", "idempotencyKey"]}),
        },
        ToolDef {
            name: agent_tool_names::SWAP_WORKER,
            description: "Move one of your workers to a new chat on another harness, model or account, for example off a provider near its cap. Mast starts a successor on the same item and keeps the old chat. It tries to save the checkout as a checkpoint before starting the successor. chat is a worker you created or one in your item's subtree. Omit harness and model to keep the worker's. By default the swap waits for the worker's turn to end; when=now interrupts a running turn first, which can cut off a tool call. idempotencyKey is optional (derived per turn when omitted); a chat is swapped once.",
            input_schema: json!({"type":"object", "properties": {
                "chat": {"type":"string", "description":"The worker's chat id or unique prefix (at least six characters)."},
                "harness": {"type":"string", "description":"Target harness id (see list_harnesses)."},
                "model": {"type":"string", "description":"Target model id (see list_models); reasoning and model options reset for a new model."},
                "accountId": {"type":"string", "description":"Managed account of the target harness; omit for the project's default."},
                "when": {"type":"string", "enum":["after_turn","now"], "default":"after_turn"},
                "reason": {"type":"string", "description":"Short reason recorded with the request, at most 200 characters."},
                "idempotencyKey": turn_idempotency_key_schema()
            }, "required":["chat"]}),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[7],
            description: "With workItemId, reuse a live chat on that item and send it the prompt using the composer's auto delivery (a running worker is steered, unlike a plain send_message note); set newChat to true to force a new chat, and always for a reviewer or a second, parallel worker on the same item (without it the call reuses the live worker, and a reused idempotency key with different inputs is refused). Create a chat in a Space (or without a Space on a device) with a harness and model. Mast tools, worker reports and Required Actions work for claude-code, codex and antigravity workers; worker approvals reach the user as prompts, and pending approvals wake the orchestrator. The new chat records your chat as its parent (parentChatId); a child in your Space inherits your work item and instructions. To run work on an allowed work item, pass `workItemId`: the child is started for that item (the same way Start Chat on an item is), attached to it with that item's effective instructions and execution setup, and a `prompt` is required when starting a new chat (`cwd` and `branch` come from the item, so they are refused). `workItemId` must be your own item, one of its descendants, or anything inside your project (the nearest ancestor marked as a project; see `work_outline_read_subtree`; create items with `work_outline_create_child`). If `workItemId` is a project that has a worker destination (e.g. its \"Tasks\" container), the chat starts for that destination. Without `workItemId`, a chat inside a project that has a worker destination (and a `prompt`) starts its worker on a NEW item created under that destination, titled from `title` or the prompt, instead of nesting under your own item. Finished workers (`archivable: true` in list_chats / get_chat) can be archived with `archive_chat`. A child reports back with `report_to_parent` (queued, batched into your next \"Worker updates:\" when you are idle); suggest a compact STATUS / RESULT / NEXT report of at most 5 lines, without restating the task; you can also collect its result with `wait_for_turn` / `read_chat`, or from the Required Actions it raises (use `work_outline_read_subtree` for open requests). Optionally send a first prompt and wait for the reply. Returns the new chat id. When you run inside a Mast chat, idempotency_key (idempotencyKey also works) is optional: when omitted Mast derives one from the call, your chat and the turn, so a retry in the same turn returns the same chat (never a duplicate); pass your own to retry in a later turn (the same key with different inputs is an error). The chat is created in your own Space on your device, with a sandbox no wider than yours (a child is Ask unless `autoApprove: true`, allowed only when you are on Auto).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "idempotency_key": { "type": "string", "description": "Optional; derived from the call, your chat and the turn when omitted. The same key returns the same chat; a new chat needs a new key." },
                    "newChat": { "type": "boolean", "default": false, "description": "Start a separate assignment (a reviewer or a parallel worker) instead of reusing or continuing the item's existing worker. Without it, a worker of yours that stopped is continued as a hand-off that keeps its assignment, worktree and settings." },
                    "standingRole": { "type": "string", "enum": ["lead", "coordinator", "manager"], "description": "Manager or Lead: start the child as the Lead (lead) or Coordinator of workItemId. Manager only: start the child as the Manager of a project under yours (manager)." },
                    "role": { "type": "string", "enum": ["verifier", "reviewer"], "description": "Start a review chat on the narrower Verifier tool catalog; needs workItemId." },
                    "peer": { "type": "string", "description": "With standingRole lead: run the Lead on this paired device (its saved name). Your engine counts it with your local Leads and checks its lease, then creates it there; send its first prompt with the paired device's send_message." },
                    "peerProject": { "type": "string", "description": "With peer: the Space id on the paired device (its list_projects)." },
                    "workItemId": { "type": "string", "description": "Start the child for your chat's item, a descendant, or any item inside your project. Requires prompt; incompatible with cwd and branch." },
                    "project": { "type": "string", "description": "Space id, path, or name. Required unless device is given." },
                    "device": { "type": "string", "description": "Host device (id or name) for a chat without a Space; defaults to this device." },
                    "parent": { "type": "string", "description": "Parent chat to record (id, prefix, or title). Defaults to the chat you are speaking from. On a paired device's server (`MAST_PEER_URL`) this is your own chat id on your machine (`whoami` on your own Mast server): the worker's `report_to_parent` reports are collected back into that chat as Worker updates." },
                    "harness": { "type": "string", "description": "Harness id (see list_harnesses). Defaults to claude-code when available." },
                    "model": { "type": "string", "description": "Model id from list_models. Omit for Mast's default for the harness (Claude Code: claude-opus-5-5). A worker started for a work item gets the Space's worker default instead (Claude Code: claude-sonnet-5-5 unless the Space chose another)." },
                    "reasoning": { "type": "string", "description": "Reasoning level the model supports (e.g. low, medium, high, max)." },
                    "sandbox": { "type": "string", "enum": ["read-only", "workspace-write", "danger-full-access"], "default": "workspace-write" },
                    "contextWindow": { "type": ["string", "integer"], "description": "Context window for the child, one of the choices list_models shows for the model (Codex: \"default\" or a token count the model lists, such as 250000; Claude: default, 200k, 250k, 500k, 750k or 1m). Omit it and a Codex worker started for a work item gets the Space's worker default (200K); a Claude work-item launch without it starts at 200k; every other chat keeps the model's window. Ignored when an existing chat on the item is reused." },
                    "autoApprove": { "type": "boolean", "default": false, "description": "Start the child on Auto (full access, never asks). Allowed only when your own chat is on Auto; otherwise refused." },
                    "title": { "type": "string", "description": "Sidebar title. Otherwise the engine titles it from the first exchange." },
                    "branch": { "type": "string", "description": "Branch label to record on the chat." },
                    "cwd": { "type": "string", "description": "Working directory override (an existing worktree path). Defaults to the Space folder." },
                    "prompt": { "type": "string", "description": "First message to send right away." },
                    "wait": { "type": "boolean", "default": false, "description": "With prompt: block until the first turn finishes and return the reply." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 600 }
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[8],
            description: "Read a chat's transcript as plain messages (newest window by default). Tool calls are summarized one per line. The result is capped at about 48 KB of text (24 KB per message, keeping each message's tail): page back with `offset: nextOffset` when `olderRemaining` is positive; `textOmittedBytes` on a message says how much of its start was cut. Reads your own chat, chats you created, and non-archived chats on items in your item subtree or project. Recorded handoff predecessors in that scope remain readable after archiving. The personal assistant chat reads every chat in every Space.",
            input_schema: chat_key_schema(json!({
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": super::DEFAULT_READ_CHAT_LIMIT, "description": "How many messages, counted from the newest." },
                "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Skip this many newest messages (paging backwards)." },
                "include_reasoning": { "type": "boolean", "default": false },
                "include_tools": { "type": "boolean", "default": true }
            })),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[9],
            description: "Send a message to a chat you created or a non-archived chat on an item in your subtree or project. Messages are attributed to your chat; a chat cannot message itself. Same-project notes can cross Ask and Auto. To reach your parent chat, call `report_to_parent` instead (`send_message` refuses your own parent). Mode 'auto' starts a turn when the chat is idle and, when the chat is running, queues the note for the end of its turn. Use mode 'steer' only to stop or redirect a running turn; 'queue' always holds for the end of the turn; 'run' starts a turn. With wait=true, 'auto' keeps the composer's delivery (it steers a running turn when the harness supports it), so the reply covers your message. A message to a finished scheduled run continues in that run chat; it never opens a follow-up chat (only the composer does). With wait=true, blocks until the turn finishes (at most 1500 s; then turn.status is \"stillRunning\", call `wait_for_turn`) and returns the assistant's reply, cut to its tail when long (turn.truncated); otherwise collect it with `wait_for_turn`. The personal assistant chat can message any chat in any Space.",
            input_schema: chat_key_schema(json!({
                "text": { "type": "string" },
                "mode": { "type": "string", "enum": ["auto", "run", "steer", "queue"], "default": "auto" },
                "wait": { "type": "boolean", "default": false },
                "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 600 },
                "holdUntilWork": { "type": "boolean", "description": "Hold the note for the recipient's next turn." },
                "idempotencyKey": { "type": "string", "description": "Optional; derived from the call, your chat and the turn when omitted. The same key sends or holds the note once." }
            })),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[10],
            description: "Send your final report (or an important update) to the chat that started you. Suggested format: STATUS: done|progress|blocked|question / RESULT / NEXT, at most 5 lines; do not restate the task. It is queued and reaches the parent in its next \"Worker updates:\" batch once the parent is idle and the user is not typing in it; the user can delay it by at most 10 min. Returns `delivery: queuedForParent`, plus `heldReason` and `nextDeliveryAtMs` while held. Text over ~4 KB is cut and marked. Errors when you have no parent chat. A worker started by a Manager on another device (a paired peer) gets `delivery: queuedForRemoteParent`: the report waits on this device until that Manager's engine collects it. The parent can turn worker reports off; then you get `parentReportsOff` for ordinary reports. To relinquish your assignment, pass finalHandback with the assignmentGeneration from work_outline_read_current and a stable idempotencyKey. Once the parent has the report, Mast may archive the finished chat; set keepChat to keep it. When you finish testing a commit in a project run by a Manager, pass `completion` with the tested commit and your test evidence: Mast then starts one reviewer on that commit and tells the parent which chat it is. Reporting the same commit again never starts a second reviewer.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "The report text." },
                    "completion": {
                        "type": "object",
                        "description": "The commit you tested and what the tests showed. Starts one review of that commit.",
                        "properties": {
                            "testedSha": { "type": "string", "description": "The tested commit, 7 to 64 hex digits." },
                            "evidence": { "type": "string", "description": "What was run and the result." },
                            "changelogFragmentPath": { "type": "string" },
                            "docDeltaPaths": { "type": "array", "items": { "type": "string" } },
                            "artifactRefs": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["testedSha", "evidence"]
                    },
                    "finalHandback": {
                        "type": "object",
                        "properties": {
                            "assignmentGeneration": { "type": "string" },
                            "idempotencyKey": idempotency_key_schema(),
                            "keepChat": { "type": "boolean", "default": false }
                        },
                        "required": ["assignmentGeneration", "idempotencyKey"]
                    }
                },
                "required": ["text"]
            }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[11],
            description: "Block until a reachable chat is no longer working (chats you created or non-archived chats on items in your subtree or project): returns completed, awaitingInput (answer with respond_to_input), errored, or timedOut, with the newest assistant message. A wait never exceeds 1500 s (the MCP client's idle limit is about 1990 s): if the chat is still working then, turn.status is \"stillRunning\" with turnId and elapsedSecs, and you call wait_for_turn again. A standalone wait returns only the last message, cut to its last 2,000 characters (turn.truncated, turn.chars; the head is dropped); use read_chat for more. The personal assistant chat can wait on any chat.",
            input_schema: chat_key_schema(json!({
                "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 3600, "default": 600 }
            })),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[12],
            description: "Stop the running turn of a chat you created (the personal assistant chat: any chat; a project manager chat: any chat in its project).",
            input_schema: chat_key_schema(json!({})),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[13],
            description: "Answer a question an agent in a chat you created (or, for a project manager chat, any chat in its project) is blocked on (see get_chat / wait_for_turn pendingInput). Use option labels (case-insensitive), or free text for open questions. question_id may be omitted for a single question; otherwise use the ids from pendingInput. Reaches chats you created (the personal assistant chat: any chat).",
            input_schema: chat_key_schema(json!({
                "request_id": { "type": "string", "description": "The pending request id. Defaults to the chat's current pending question." },
                "answers": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question_id": { "type": "string" },
                            "labels": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["labels"]
                    }
                }
            })),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[14],
            description: "Archive a chat (hide it from the active sidebar list); archived=false restores. Reaches direct children, project workers, and for an admin chat, other chats in its Space. Direct children and admin targets do not require force. Other project workers that are not archivable require force=true and a short reason (logged). The personal assistant chat reaches any chat in any Space without force. The user can undo.",
            input_schema: chat_key_schema(json!({
                "archived": { "type": "boolean", "default": true },
                "force": { "type": "boolean", "default": false, "description": "For a non-child project worker without admin access, archive although archivable is false; needs reason." },
                "reason": { "type": "string", "description": "Short reason for the action log; required when forcing a non-archivable non-child project worker without admin access." }
            })),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[15],
            description: "Read-only. Model-fit statistics from this profile's ledger: {runs, outcomes, terminal_attempts, roles}. `roles` groups task runs by launch_role (null when the chat had none) with run counts, summed input/output tokens (`*_known_runs` says how many runs each sum covers), estimated_cost_usd_micros (null when no run was priced), priced_runs, unpriced_runs and the price_versions involved. Cost is tokens times the cached price at record time; an unpriced model leaves it empty, never zero.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::MCP_ONLY[16],
            description: "Fetch the model price list now (LiteLLM, anonymous) and return the outcome with the cached price version, fetch time and last error. A failed fetch keeps the last good prices. Past runs keep the prices they were recorded with.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
    ]
}

/// For tools that derive a key when it is omitted (naturally idempotent).
fn optional_idempotency_key_schema() -> Value {
    json!({
        "type": "string",
        "description": "Optional. Omit it and Mast derives a key from the call's arguments. Pass your own to make a retry of this exact call replay the first result."
    })
}

/// For mutations whose key, when omitted, is derived from the call's
/// arguments, the calling chat and the current turn
/// (`agent_tools::TURN_KEY_TOOLS`).
fn turn_idempotency_key_schema() -> Value {
    json!({
        "type": "string",
        "description": "Optional: omitted, Mast derives one per call and turn. Pass your own to retry in a later turn."
    })
}

fn idempotency_key_schema() -> Value {
    json!({
        "type": "string",
        "description": "Stable key for this change. Reuse it when you retry the same call (the retry returns the first result and changes nothing); use a new key for a new change."
    })
}

/// The Work Outline agent tools (agent mode only). The engine authorizes
/// each call against the calling Chat; arguments are camelCase like the
/// rest of the Work Outline wire.
pub(super) fn work_outline_catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: agent_tool_names::QUOTA_STATUS,
            description: "Read this device's cached account quota windows and any recorded token totals for your chat.",
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        },
        ToolDef {
            name: agent_tool_names::READ_CURRENT,
            description: "Your chat's Work Outline item: title, status, path, children, the effective instructions it inherits, and its open user action requests. Null when your chat is not associated with an item. In Spaces with Linear turned on, also `linearIssue` (the linked Linear ticket of the item or its nearest ancestor, including its description) and `linearProject` (the nearest linked Linear project).",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::READ_SUBTREE,
            description: "Read-only view of your chat's work item (or a descendant) and everything below it as a nested tree: per item its id, title, status and effectiveStatus, the chats attached to it (id, title, url, status working/awaitingInput/errored/idle, lastMessageAt), and its open user action requests (id, text, detail, detailTruncated, originChatId, createdAt; detail is capped at 1000 characters, so when detailTruncated is true read the full text with `read_chat` on originChatId). By default completed items and their subtrees are omitted unless they contain open requests or non-archived working or awaitingInput chats; `completedOmitted` counts omitted direct children per parent. Set `includeCompleted` to include them. Archived items remain controlled by `includeArchived`. The requested root is always shown. Use it to see children and their requests. Link sessions in replies as [session title](url); these open directly inside Mast. Limited to your item's subtree, or your project when you are inside one (pass `workItemId` to read a sibling such as Tasks); at most 300 items (`truncated` says when more exist; `childrenOmitted` marks items whose children were cut by `maxDepth` or the cap).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workItemId": { "type": "string", "description": "Your chat's item, a descendant, or any item inside your project. Defaults to the project's worker destination, else your chat's item." },
                    "maxDepth": { "type": "integer", "minimum": 0, "maximum": 8, "default": 4, "description": "Levels of descendants below the item to include." },
                    "includeArchived": { "type": "boolean", "default": false, "description": "Also list archived items and chats." },
                    "includeCompleted": { "type": "boolean", "default": false, "description": "Also list completed items and their subtrees." }
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::HEALTH,
            description: "Read-only cleanup checks for your work item or a descendant. Results use cached Linear and PR facts; missing PR details are queued through the existing throttled cache and unknown facts are reported separately.",
            input_schema: json!({ "type": "object", "properties": {
                "workItemId": { "type": "string", "description": "Your item or a descendant; defaults to your item." }
            }}),
        },
        ToolDef {
            name: agent_tool_names::WORK_QUEUE_READ,
            description: "Read your project's work queue in order with each entry's live state (running, stalled with its reason, ready, blocked, done), whether its pull request facts are still pending, and any waiting reason. Also whether the queue is paused and who paused it and why. Only the project's Manager role holder or an admin chat can call it.",
            input_schema: json!({ "type": "object", "properties": {
                "projectId": { "type": "string", "description": "Defaults to the project you manage. An admin chat names any project of its Space." }
            }}),
        },
        ToolDef {
            name: agent_tool_names::WORK_QUEUE_SET,
            description: "Change your project's work queue. action `place` queues the item or moves it (position: first, last, {before: id} or {after: id}; an anchor must already be queued in the project), `remove` takes it out, `prerequisites` sets the items of the project that must be complete before this one is offered (an empty list clears them; the queue shows the item as waiting, with the reason), `completion` sets what counts as this item being complete for items waiting on it (`reported`: done as the queue derives it; `landed`: its pull request merged or a person completed it, so a worker's report and passing tests alone are not enough), `offload` marks it waiting on someone else (needs reason; waitingUntil defaults to 7 days) so the queue shows it blocked, `resume` clears that mark. Only items inside your project; a retry with the same idempotencyKey (derived per turn when omitted) changes nothing twice. Replies with the queue after the change. Only the project's Manager role holder or an admin chat can call it; the role is checked on every call, so a hand-off takes effect at once.",
            input_schema: json!({ "type": "object", "properties": {
                "workItemId": { "type": "string", "description": "An item inside your project." },
                "action": { "type": "string", "enum": ["place", "remove", "prerequisites", "completion", "offload", "resume"] },
                "position": { "description": "For place: \"first\", \"last\" (default), {\"before\": id} or {\"after\": id}." },
                "prerequisites": { "type": "array", "items": { "type": "string" }, "description": "For prerequisites: item ids of the project, at most 8; [] clears." },
                "completion": { "type": "string", "enum": ["reported", "landed"], "description": "For completion." },
                "reason": { "type": "string", "description": "Required for offload." },
                "waitingUntil": { "description": "For offload: a future unix-ms or ISO time." },
                "idempotencyKey": turn_idempotency_key_schema()
            }, "required": ["workItemId", "action"] }),
        },
        ToolDef {
            name: agent_tool_names::WORK_QUEUE_PAUSE,
            description: "Pause or resume auto-start for your project's work queue; a running worker is never interrupted. A Manager must give a reason to pause or resume; an admin may omit it. A pause's reason is shown beside the pause in the Tracker and on the project page; a resume's reason is not kept. A Manager can lift only a pause a Manager set: a pause set by the user or an admin can be lifted only by them. Only the project's Manager role holder or an admin chat can call it.",
            input_schema: json!({ "type": "object", "properties": {
                "paused": { "type": "boolean" },
                "reason": { "type": "string", "description": "Why, at most 500 characters. Required for a Manager (pause and resume), optional for an admin." },
                "projectId": { "type": "string", "description": "Defaults to the project you manage." },
                "idempotencyKey": turn_idempotency_key_schema()
            }, "required": ["paused"] }),
        },
        ToolDef {
            name: agent_tool_names::MERGE_QUEUE_ARM,
            description: "Arm or disarm auto-landing for one lead's integration branch. Armed, the merge queue lands reviewed, tested completions only onto the local mast/int/<project>/<lead> ref; it never touches origin, main, v0.3.0 or david-rolling, which stay a manual fast-forward. Arming needs buildArgv and expectedGeneration. Only the project's Manager can call it.",
            input_schema: json!({ "type": "object", "properties": {
                "lead": { "type": "string" },
                "armed": { "type": "boolean" },
                "buildArgv": { "type": "array", "items": { "type": "string" }, "description": "Required to arm." },
                "buildTimeoutSecs": { "type": "integer" },
                "acceptSameFamilyReviewer": { "type": "boolean" },
                "reason": { "type": "string", "description": "Why, when disarming." },
                "expectedGeneration": { "type": "integer", "minimum": 0, "description": "Required to arm: 0 for a lane never armed, else the armGeneration you last read. A replay of an arm that took is a no-op; a stale one is refused." },
                "projectId": { "type": "string", "description": "Defaults to the project you manage." }
            }, "required": ["lead", "armed"] }),
        },
        ToolDef {
            name: agent_tool_names::LIVING_DOC_REGISTER,
            description: "Register/unregister a project Living Doc, link REQ ids; op exempt (Manager/admin; commit, reason) excuses a land from doc debt.",
            input_schema: json!({ "type": "object", "properties": {
                "doc": { "type": "string", "description": "Repo path or artifact:<id>." },
                "op": { "type": "string", "enum": ["register", "unregister", "exempt"] },
                "commit": { "type": "string" },
                "reason": { "type": "string" },
                "owner": { "type": "string", "description": "Owner item." },
                "linkedReqIds": { "type": "array", "maxItems": 64, "items": { "type": "string" }, "description": "Plan REQ ids, at most 64; [] clears." },
                "watchGlobs": { "type": "array", "items": { "type": "string" }, "description": "Repo globs." },
                "projectId": { "type": "string", "description": "Defaults to your project." },
                "idempotencyKey": turn_idempotency_key_schema()
            }, "required": ["doc"] }),
        },
        ToolDef {
            name: agent_tool_names::SPEC_LOOP,
            description: "Manager/admin: start (resume), stop or read the project's spec loop S0-S7. Never starts on its own.",
            input_schema: json!({ "type": "object", "properties": {
                "op": { "type": "string", "enum": ["start", "stop", "status"] },
                "specArtifactId": { "type": "string", "description": "First start: the spec artifact." },
                "projectId": { "type": "string", "description": "Defaults to your project." }
            }, "required": ["op"] }),
        },
        ToolDef {
            name: agent_tool_names::CREATE_CHILD,
            description: "Create a work item under your chat's item, a descendant, or an item inside your project. The item records your chat as its creator. Required: title. Optional: description, parentWorkItemId, status, idempotencyKey (derived per turn when omitted). Without parentWorkItemId, a chat inside a project creates the item in the project's worker destination (e.g. its \"Tasks\" container) when it has one, otherwise under your own item; the reply says which (resolvedToWorkerDestination). Inside a project you may also name any item of that project (e.g. a sibling Tasks container) as parentWorkItemId.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "linearIssue": { "type": "string", "description": "Linear issue identifier or URL." },
                    "parentWorkItemId": { "type": "string", "description": "Your chat's item, a descendant, or any item inside your project. Defaults to the project worker destination if configured, otherwise your chat's item." },
                    "status": { "type": "string", "enum": ["pending", "active"], "default": "pending" },
                    "idempotencyKey": turn_idempotency_key_schema()
                },
                "required": ["title"]
            }),
        },
        ToolDef {
            name: agent_tool_names::LINK,
            description: "Attach a Linear issue, Linear project, or GitHub pull request to your work item or a descendant. Supply exactly one reference. No network request is made.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workItemId": { "type": "string" },
                    "linearIssue": { "type": "string" },
                    "linearProject": { "type": "string", "description": "Linear project URL or id." },
                    "pullRequest": { "type": "string" },
                    "idempotencyKey": turn_idempotency_key_schema()
                },
                "required": ["workItemId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::EXTERNAL_RUN_UPSERT,
            description: "Record a run that executes outside a local harness (a GitHub Codespace is the first kind) on your work item or a descendant, or update one. Identity is (work item, runTag), so repeating a call leaves the recorded fields as they were and a second call updates only the fields it supplies. Set expectedAlive false or an outcome (done, failed, abandoned) to end the run; an ended run needs reopen to be expected alive again. Required: runTag. Optional: workItemId (defaults to your item), kind, codespaceName, displayName, provider, sessionId, branch, ownerChatId, idempotencyKey (derived when omitted). This records intent only: it starts, stops and contacts nothing.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "runTag": { "type": "string", "description": "Unique within the item." },
                    "workItemId": { "type": "string", "description": "Your item or a descendant; defaults to your item." },
                    "kind": { "type": "string", "description": "Defaults to codespace." },
                    "codespaceName": { "type": "string" },
                    "displayName": { "type": "string" },
                    "provider": { "type": "string", "description": "claude or codex." },
                    "sessionId": { "type": "string" },
                    "branch": { "type": "string" },
                    "ownerChatId": { "type": "string" },
                    "expectedAlive": { "type": "boolean", "description": "False ends the run." },
                    "outcome": { "type": "string", "enum": ["done", "failed", "abandoned"], "description": "Ends the run." },
                    "reopen": { "type": "boolean", "description": "Expect an ended run alive again. Cannot be combined with expectedAlive false or an outcome." },
                    "idempotencyKey": optional_idempotency_key_schema()
                },
                "required": ["runTag"]
            }),
        },
        ToolDef {
            name: agent_tool_names::EXTERNAL_RUN_LIST,
            description: "Read-only: the runs recorded on your work item or a descendant (or a work item in your project). Each live run carries a compact obs (state, time in state, age of the observation, a short reason) from the hosting device's read-only poller, and capacity is one line (running/cap, boxes). Ended runs are left out unless includeEnded is true. Optional: workItemId, includeEnded, observed (false omits obs and capacity; \"full\" adds exit code and idle seconds).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workItemId": { "type": "string", "description": "Your item, a descendant, or any item inside your project; defaults to your item." },
                    "includeEnded": { "type": "boolean", "default": false },
                    "observed": {
                        "description": "false omits obs and capacity; \"full\" adds exit code and idle seconds.",
                        "oneOf": [{ "type": "boolean" }, { "type": "string", "enum": ["full"] }],
                        "default": true
                    }
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::CODESPACE_TASK,
            description: "Use the owning Space host's configured Codespace launcher and full playbook. Request approval for the exact action and scope, then call execute after the user approves. Execute queues background work. Read status with the same inputs. Launch takes a fresh box and records its identity on your work item or a descendant. Resume uses the original box, tag, provider and session. Inspect is read-only and needs no approval. Stop requires verified PR, CI, review and evidence. Cleanup requires an opted-in Space, a stopped box, a merged PR and preserved transcript. This is separate from tracking-only external-run upsert.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["launch", "resume", "inspect", "stop", "cleanup"] },
                    "mode": { "type": "string", "enum": ["requestApproval", "execute", "status"] },
                    "workItemId": { "type": "string" },
                    "scope": { "type": "string", "description": "Verified scope and resolved decisions, required for launch and resume." },
                    "idempotencyKey": optional_idempotency_key_schema()
                },
                "required": ["action", "mode"]
            }),
        },
        ToolDef {
            name: agent_tool_names::ASSOCIATE_CURRENT_CHAT,
            description: "Associate your own chat with a work item of its Space (never another chat). Required: workItemId. Optional: idempotencyKey (derived when omitted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workItemId": { "type": "string" },
                    "idempotencyKey": optional_idempotency_key_schema()
                },
                "required": ["workItemId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::SET_STATUS,
            description: "Mark an item active or completed, or set waitingUntil (Unix milliseconds) when work is intentionally paused. Set waitingUntil and waitingReason to null to clear them. Waiting prevents auto-continue; when due it appears in Needs-you without starting a worker. idempotencyKey is derived when omitted (per turn for waiting changes). Completing an item fails while it has open asks, reviews or choices (resolve them first); your own open `handoff` requests (Ready to merge) do not block it and stay open for the user. Defaults to your chat's item; descendants are also allowed. Work item IDs accept unique prefixes of at least 6 characters.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workItemId": { "type": "string", "description": "Defaults to your chat's item." },
                    "status": { "type": "string", "enum": ["active", "completed"] },
                    "waitingUntil": { "type": ["integer", "null"], "description": "Unix milliseconds, or null to clear." },
                    "waitingReason": { "type": ["string", "null"], "maxLength": 200, "description": "Short reason, at most 200 characters, or null to clear." },
                    "idempotencyKey": optional_idempotency_key_schema()
                },
                "required": [],
                "anyOf": [{"required": ["status"]}, {"required": ["waitingUntil"]}, {"required": ["waitingReason"]}]
            }),
        },
        ToolDef {
            name: agent_tool_names::CREATE_USER_ACTION_REQUEST,
            description: "Use this, alongside asking in chat and instead of relying only on your built-in ask-user prompt, whenever your chat's work item is blocked on a decision, approval, or missing information from the user; it stays open in Required Actions until resolved. Put a one-line question in `request`, context in `detail`, and a `dedupeKey` per topic. Calling again with the same key updates your open request. A plan approval linked to a plan shares that plan's card. The user may answer via Required Actions' Reply & resolve, which arrives as a chat message starting `Re: \"…\"`; resolve the matching request when it does. Check that your chat has a work item with `work_outline_read_current`. Use your built-in quick question prompt only for small clarifications that do not block the work item. Required: request. idempotencyKey is derived per turn when omitted (a dedupeKey stands in for it). Use kind to distinguish ask, review, approve, choose, handoff (finished work), and notice (FYI); optional priority is blocking, normal, or fyi. Optional: kind, priority, options, links, facts, detail, dedupeKey, toolCallId. Options have an id, label, and optional detail. Links target artifact, file, diff, pr, chat, or https url; at most eight links and eight facts. Labels are limited to 40 characters and fact values to 120; longer text is truncated with a warning.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "request": { "type": "string", "description": "The concise question or requested action." },
                    "kind": { "type": "string", "enum": ["ask", "review", "approve", "choose", "handoff", "notice"], "description": "What the user should do; defaults to ask. Use handoff for finished work and notice for FYI." },
                    "priority": { "type": "string", "enum": ["blocking", "normal", "fyi"], "description": "Optional grouping override." },
                    "links": { "type": "array", "maxItems": 8, "items": { "type": "object", "required": ["label", "target"], "properties": { "label": { "type": "string", "maxLength": 40 }, "target": { "type": "object", "oneOf": [
                        { "properties": { "type": { "const": "artifact" }, "id": { "type": "string" } }, "required": ["type", "id"] },
                        { "properties": { "type": { "const": "file" }, "path": { "type": "string" }, "line": { "type": "integer", "minimum": 1 } }, "required": ["type", "path"] },
                        { "properties": { "type": { "const": "diff" }, "branch": { "type": "string" } }, "required": ["type"] },
                        { "properties": { "type": { "const": "pr" }, "url": { "type": "string" } }, "required": ["type", "url"] },
                        { "properties": { "type": { "const": "chat" }, "id": { "type": "string" } }, "required": ["type", "id"] },
                        { "properties": { "type": { "const": "url" }, "url": { "type": "string" } }, "required": ["type", "url"] }
                    ] } } } },
                    "options": { "type": "array", "items": { "type": "object", "required": ["id", "label"], "properties": { "id": { "type": "string", "maxLength": 120 }, "label": { "type": "string", "maxLength": 120 }, "detail": { "type": "string", "maxLength": 1000, "description": "What choosing this option means: consequences, cost, what proceeds." }, "recommended": { "type": "boolean", "description": "Mark your recommended option (at most one). It gets a badge and a one-click button." } } } },
                    "facts": { "type": "array", "maxItems": 8, "items": { "type": "object", "required": ["label", "value"], "properties": { "label": { "type": "string", "maxLength": 40 }, "value": { "type": "string", "maxLength": 120 } } } },
                    "detail": { "type": "string" },
                    "dedupeKey": { "type": "string", "description": "An open request raised by this chat with the same key is updated in place." },
                    "toolCallId": { "type": "string" },
                    "idempotencyKey": turn_idempotency_key_schema()
                },
                "required": ["request"]
            }),
        },
        ToolDef {
            name: agent_tool_names::GET_USER_ACTION_REQUEST,
            description: "Read a request in your scope, including its kind and resolution outcome and values. Required: requestId; a unique prefix of at least 6 characters is accepted.",
            input_schema: json!({"type": "object", "properties": {"requestId": {"type": "string"}}, "required": ["requestId"]}),
        },
        ToolDef {
            name: agent_tool_names::RESOLVE_USER_ACTION_REQUEST,
            description: "Resolve a user action request your chat, or a chat it created (a child started with `create_chat`), raised once the user has answered, in chat or via a chat message starting `Re: \"…\"` from Required Actions' Reply & resolve, if it is still open (see `work_outline_read_current`). Do not leave answered requests open. Within your project you may also resolve requests of chats you did not create. When the user answered YOU in chat (not in Required Actions), use `answer_user_action_request` so their answer reaches the request's chat with provenance. Required: userActionRequestId (a unique prefix of at least 6 characters is accepted). Optional: resolution (a note), outcome (done, superseded, declined), idempotencyKey (derived when omitted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "userActionRequestId": { "type": "string" },
                    "resolution": { "type": "string" },
                    "outcome": { "type": "string", "enum": ["done", "superseded", "declined"] },
                    "idempotencyKey": optional_idempotency_key_schema()
                },
                "required": ["userActionRequestId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::ANSWER_USER_ACTION_REQUEST,
            description: "Carry the user's own answer to an open Required Action. When the user answers a request in YOUR chat (for example they tell you to go ahead), call this with the request id and the id of their message instead of relaying their wording with `send_message` (a relayed message is never accepted as approval). You pass only pointers: `userMessageId` must be a message the user typed in your own chat (find its id with `read_chat` on yourself), written after the request; assistant messages, messages from other agents, and Mast system or wake messages are refused. Mast delivers it to the request's origin chat as the user's own `Re: \"…\"` reply and resolves the request as the user's answer. Reaches requests of your own chat, chats you created, and items in your item's subtree or your project. Required: requestId (a unique prefix of at least 6 characters is accepted), userMessageId. Optional: idempotencyKey (derived per turn when omitted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "requestId": { "type": "string", "description": "The open request (see work_outline_read_subtree)." },
                    "userMessageId": { "type": "string", "description": "The user's message in your own chat." },
                    "idempotencyKey": turn_idempotency_key_schema()
                },
                "required": ["requestId", "userMessageId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::APPLY_CONTAINER_TEMPLATE,
            description: "Make an item follow its parent's child template (the structure and live instructions configured on a container such as \"Projects\"). Pass the container to apply it to every direct child that doesn't follow yet, or one item under it. Existing sub-items are matched by title and adopted; missing ones are created; nothing is deleted or moved. Only the user edits a child template's rules. Required: workItemId. Optional: idempotencyKey (derived when omitted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workItemId": { "type": "string", "description": "A container with a child template, or an item under it." },
                    "idempotencyKey": optional_idempotency_key_schema()
                },
                "required": ["workItemId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::PROPOSE_INSTRUCTION,
            description: "Propose an instruction change for user review. For edit/remove provide instructionId from work_outline_read_current. Template-linked instructions propose changes to their child template. For add, target childTemplate defaults to the node followed by your item, or the template root for a direct child. If the template or node cannot be resolved, the call fails. Alternatively, ruleNodePath is an array of child rule titles from the template root. Target mastGlobal proposes a Mast-global instruction (applies to every chat; add only, only the user approves). Required: text for add/edit. Optional: idempotencyKey (derived per turn when omitted).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["add", "edit", "remove"], "default": "add" },
                    "instructionId": { "type": "string" },
                    "text": { "type": "string" },
                    "rationale": { "type": "string" },
                    "target": { "type": "string", "enum": ["item", "parent", "spaceRoot", "childTemplate", "mastGlobal"], "default": "item" },
                    "containerWorkItemId": { "type": "string" },
                    "ruleNodeId": { "type": "string" },
                    "ruleNodePath": { "type": "array", "items": { "type": "string" } },
                    "toolCallId": { "type": "string" },
                    "idempotencyKey": turn_idempotency_key_schema()
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::PROPOSE_APPROVAL_RULE,
            description: "Propose a command approval rule for user review. Creates a Required Action; never enables a rule. The user can review and accept it there.",
            input_schema: json!({ "type": "object", "properties": {
                "label": {"type": "string"}, "argvPrefix": {"type": "array", "items": {"type": "string"}},
                "commandRegex": {"type": "string"}, "cwdScope": {"type": "string"},
                "harness": {"type": "string", "enum": ["codex", "claude-code", "any"]},
                "rationale": {"type": "string"}, "idempotencyKey": {"type": "string", "description": "Optional; the card is deduplicated by its rule."}
            }, "required": ["label"] }),
        },
        ToolDef {
            name: agent_tool_names::ADMIN,
            description: "ADMIN CHATS AND PROJECT MANAGER CHATS ONLY (the user grants admin per chat and Space, with an expiry; a project manager holds this for its project with no expiry; refused otherwise). A project manager is limited to items and chats inside its own project: it cannot create at, move out of, or touch anything beyond the project subtree, cannot move, archive or re-flag the project item itself, and has no instruction-proposal steps. Batch of outline changes anywhere in your granted Space, attributed to you as an admin chat and undoable per turn by the user. Child template rules are managed with template_set and applied with template_apply. A project is an outline item marked as a project. steps[] ops: create{parentId?,title,description?,status?,ref?} rename{itemId,title} describe{itemId,description|null} move{itemId,parentId|null,position?} group{title,itemIds[],parentId?} status{itemId,status} archive{itemId} restore{itemId} project{itemId,isProject} destination{itemId,destinationId|null} convert_to_project{itemId,destinationId?} assign_chat{chatId,itemId|null} instruction_add{itemId|null,text} instruction_edit{instructionId,text} instruction_remove{instructionId} proposal_accept{proposalId,text?} proposal_dismiss{proposalId,reason?} resolve_request{requestId,note?} template_set{itemId,template|null} template_apply{itemId}. Submit setProjectCoordination{workItemId,coordination,operationId,userMessageId?} as a single step. Supply the user message ID for an exact request or retry the same operation after the user approves its Required Action. `$ref` names an item an earlier step created. dryRun:true previews. Over 10 steps nothing runs: you get a preview plus confirmToken and an \"Approve bulk change\" Required Action; wait for the user to resolve it themself, then repeat the SAME steps with confirmToken (30 min, one use). {read:true,maxDepth?} lists the Space tree, open requests and proposals. Never reaches other Spaces, Linear/GitHub, or irreversible deletes. Required: idempotencyKey.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "steps": { "type": "array", "items": { "type": "object", "properties": { "op": { "type": "string" } }, "required": ["op"] } },
                    "dryRun": { "type": "boolean" },
                    "confirmToken": { "type": "string" },
                    "read": { "type": "boolean" },
                    "maxDepth": { "type": "integer" },
                    "idempotencyKey": idempotency_key_schema()
                },
                "required": ["idempotencyKey"]
            }),
        },
        ToolDef {
            name: agent_tool_names::WORKFLOW_PACK_EXPORT,
            description: "ADMIN CHATS ONLY. Export the Space's Work Outline setup (instructions per item path, and project templates) as a workflow pack: returns `pack` and the `redactions` made (credentials, and in share mode emails and home paths; detection is incomplete, so review before sharing). Writes nothing. Optional: mode (share, the default, or full).",
            input_schema: json!({
                "type": "object",
                "properties": { "mode": { "type": "string", "enum": ["share", "full"], "default": "share" } }
            }),
        },
        ToolDef {
            name: agent_tool_names::WORKFLOW_PACK_PREVIEW_IMPORT,
            description: "ADMIN CHATS ONLY. Read a workflow pack file on this device and preview importing it into the Space; changes nothing. Returns `previewId`, the `scopes` (instructions by item path, with the destination's current text and any missing items to create) and the `templates`; a scope or template whose `current` differs from its `incoming` is a conflict that apply needs a resolution for. Required: path.",
            input_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string", "description": "Absolute path of the pack file." } },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: agent_tool_names::WORKFLOW_PACK_APPLY,
            description: "ADMIN CHATS ONLY. Apply a previewed workflow pack in one all-or-nothing step and return a receipt. Fails, changing nothing, if the Space changed since the preview. Every conflict needs a resolution in `resolutions`: {scopes:[{itemPath:[titles], resolution}], templates:[{name, resolution}]} where resolution is skip (keep the destination's), append (instructions only: add the missing ones) or replace (archive the destination's instructions or swap the template body). Items the pack needs are created. Required: previewId. Optional: resolutions. Undo with work_outline_workflow_pack_undo.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "previewId": { "type": "string" },
                    "resolutions": {
                        "type": "object",
                        "properties": {
                            "scopes": { "type": "array", "items": { "type": "object", "properties": {
                                "itemPath": { "type": "array", "items": { "type": "string" } },
                                "resolution": { "type": "string", "enum": ["skip", "append", "replace"] }
                            }, "required": ["itemPath", "resolution"] } },
                            "templates": { "type": "array", "items": { "type": "object", "properties": {
                                "name": { "type": "string" },
                                "resolution": { "type": "string", "enum": ["skip", "replace"] }
                            }, "required": ["name", "resolution"] } }
                        }
                    }
                },
                "required": ["previewId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::WORKFLOW_PACK_UNDO,
            description: "ADMIN CHATS ONLY. Undo a workflow pack apply from its receipt. Refuses, changing nothing, if anything the import added or replaced was edited, moved, or used since. Required: receiptId.",
            input_schema: json!({
                "type": "object",
                "properties": { "receiptId": { "type": "string" } },
                "required": ["receiptId"]
            }),
        },
        ToolDef {
            name: agent_tool_names::WORKFLOW_PACK_RECEIPTS,
            description: "ADMIN CHATS ONLY. List the Space's workflow pack import receipts, newest first, with what each added and whether it was undone.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
    ]
}

/// The planning artifact tools (agent mode only;
/// `docs/planning-artifact-conventions.md`). The engine scopes each call to
/// the calling Chat's work item (or the Chat).
pub(super) fn artifact_catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: agent_tool_names::ARTIFACT_PUBLISH,
            description: "Publish every file you wrote that the user should see (plan, diagram, state machine, option comparison) as a planning artifact of your chat's work item. Mast copies it into the work item's artifact folder (<canonical checkout>/.mast/artifacts/<work item>/), records a revision when the content changed, and returns {artifactId, revision, url, storedPath}. Later publishes with the same title and role add revisions to the same artifact. Link it in your message as [title](mast-artifact:<artifactId>), never as a bare path. HTML: write <name>.fragment.html (body content only) and publish it; a sibling <name>.preview.html is copied too. Options: publish the JSON manifest with kind options; its fragments are copied with it. Side by side renders each option at a fixed design width (default 1100 px) and scales it to the column, so set `designWidth` (px) on each manifest entry or at the top level, or `data-mast-design-width` in the fragment. A project's Manager, which cannot write files, publishes its Manager status with inline `content` instead of `path`, with title \"Manager status\" and role \"manager-status\"; no one else may use `content`.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The file you wrote: absolute, or relative to your working directory (your worktree, the Space folder, or a temp folder). Not used with `content`." },
                    "content": { "type": "string", "description": "The whole document as text, instead of a file. Only the project Manager's status record (role manager-status)." },
                    "title": { "type": "string", "description": "Human title, e.g. \"Receiving flow — plan\". Same title + role on the same work item = same artifact." },
                    "kind": { "type": "string", "enum": ["markdown", "html-fragment", "html-page", "mermaid", "image", "options", "decision-sheet", "plan"], "description": "Structured plan JSON uses kind plan; otherwise defaults from the file extension." },
                    "role": { "type": "string", "description": "plan, diagram, state-machine, comparison, or doc (free-form)." },
                    "note": { "type": "string", "description": "One line: what changed in this revision." },
                    "pinAsPlan": { "type": "boolean", "default": false, "description": "Make this the work item's plan (unpins the previous one)." },
                    "addressedComments": { "type": "array", "items": { "type": "string" }, "description": "Comment ids (C-n from artifact_get_plan) this revision addresses; they are marked resolved." },
                    "idempotencyKey": { "type": "string", "description": "Optional; derived from the call, your chat, the turn and the file's bytes when omitted, so republishing an edited file adds a revision. Reuse your own to retry." }
                },
                "required": ["title", "note"],
                "anyOf": [{ "required": ["path"] }, { "required": ["content"] }]
            }),
        },
        ToolDef {
            name: agent_tool_names::ARTIFACT_GET_PLAN,
            description: "The pinned plan of your chat's work item: {artifactId, title, revision, storedPath, content, openQuestions, unverifiedClaims, answeredQuestions: [{id, answer, at, revision}], comments: [{id, text, quote, anchor, revision, at, anchorStatus}], pickedOptions: [{artifactId, title, optionId, label, note, at, revision}]}, or null. answeredQuestions are answers the user gave in Mast (the plan's question card or Required Actions) that the document may not reflect yet: fold each into the plan (`status: resolved` + `decision:`) in your next revision. comments are the open comments on an HTML or Mermaid plan, each with its anchor and quoted text (anchorStatus found|outdated|unknown): address them in the next revision and pass their ids as addressedComments to artifact_publish. pickedOptions are the options the user picked on your options artifacts (also in the plan-less reply): continue with that option. Call it at the start of every chat under a work item; if a plan exists, work from it and publish new revisions of it instead of writing a new one.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: agent_tool_names::ARTIFACT_GET_DECISIONS,
            description: "Read sent decisions for a decision sheet in your work item, including row IDs, outcomes, notes, timestamps, revisions, and IDs no longer present in the sheet.",
            input_schema: json!({"type": "object", "properties": {"artifactId": {"type": "string"}}, "required": ["artifactId"]}),
        },
        ToolDef {
            name: agent_tool_names::CONTEXT_READ_SLICE,
            description: mast_proto::context_slice::TOOL_DESCRIPTION,
            input_schema: mast_proto::context_slice::tool_input_schema(),
        },
        ToolDef {
            name: agent_tool_names::BRIEFING_READ,
            description: "Read-only. The latest results artifact (briefing) of one scheduled task, or of every task in your Space, with run times: {briefings: [{task, taskId, artifactId, title, revision, runAt (epoch ms), runAtLocal (the chat host's time zone), runId, workItemId, content, contentTruncated, contentAvailable}], needYou}. runAt is when the newest genuine revision was published; content is that revision as recorded. needYou counts open Required Actions raised by scheduled tasks: all of them in the Space (failed runs included), or only the named task's. Pass `task` (the task's current or original name, its id, or the results artifact id) for one briefing; omit it for all. Pass `index: true` for run times only, without content. contentAvailable true means content was read; false means it was not read (the file lives on another device, or its recorded content could not be read), so open the artifact in Mast instead. With index true it only says the file is on this device and a later read can still fail. Use this instead of read_chat or Notion to see what a briefing found. Pass `kind: \"manager-status\"` to read your project's Manager status record instead (one entry, content is the status document); it only returns the project the calling chat works in. Pass `kind: \"edition\"` for one Daily Briefing edition: {briefing, edition}, where `briefing` is \"global\" or \"space:<your Space id>\" (default: your Space) and `date` is YYYY-MM-DD (default: today); edition is null when there is none.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Task name, task id, or results artifact id. Omit for every task in the Space." },
                    "index": { "type": "boolean", "default": false, "description": "Run times only, no content." },
                    "kind": { "type": "string", "enum": ["scheduled-results", "manager-status", "edition"], "default": "scheduled-results", "description": "manager-status reads the project's Manager status record." },
                    "briefing": { "type": "string" },
                    "date": { "type": "string" }
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::ARTIFACT_RENDER_CHECK,
            description: "Render an artifact in the Mast window on this device and return bounded diagnostics and local PNG paths. By default, check narrow (800x800) and wide (1440x900) viewports in the current theme. Pass themes to check light and dark, up to four screenshots. Open the screenshot paths to inspect the images. Run after visual edits, fix issues, and check again. Report renderUnavailable when the tool could not render.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "artifactId": { "type": "string", "description": "A published artifact of your work item." },
                    "screenshots": { "type": "boolean", "default": false, "description": "Legacy option for older engines. Current engines return local PNG paths." },
                    "path": { "type": "string", "description": "Or an unpublished file you wrote." },
                    "kind": { "type": "string", "description": "Optional artifact kind override for a path." },
                    "viewports": {
                        "type": "array",
                        "description": "Viewports to render. Default: [{width: 800, height: 800, label: \"narrow\"}, {width: 1440, height: 900, label: \"wide\"}].",
                        "items": {
                            "type": "object",
                            "properties": {
                                "width": { "type": "integer", "minimum": 200, "maximum": 4096 },
                                "height": { "type": "integer", "minimum": 200, "maximum": 4096 },
                                "label": { "type": "string" }
                            },
                            "required": ["width", "height"]
                        }
                    },
                    "viewport": {
                        "type": "object",
                        "description": "A single viewport; replaces the default list.",
                        "properties": {
                            "width": { "type": "integer", "minimum": 200, "maximum": 4096 },
                            "height": { "type": "integer", "minimum": 200, "maximum": 4096 }
                        }
                    },
                    "themes": {
                        "type": "array",
                        "description": "Themes to render every viewport in. Default: the user's current theme only. At most 4 images (viewports x themes) per call.",
                        "items": { "type": "string", "enum": ["light", "dark"] }
                    },
                    "theme": { "type": "string", "enum": ["light", "dark"], "description": "A single theme. Default: the user's current theme." }
                }
            }),
        },
        ToolDef {
            name: agent_tool_names::REVIEW_PUBLISH,
            description: intern(format!("Publish a review for a PR or committed branch range. summary is one string of 3–8 lines separated by newlines, never an array. Every step needs id, title, file, hunks [{{newStart, newEnd}}], what, why, risk, riskNote and tags. Risk: none means no risk, low means limited risk, med means material risk, high means severe risk. Step hunks must match valid merge-base diff hunks; errors list the valid hunks. A highlight or suggested-comment anchor outside the diff does not refuse the review: it is moved onto a hunk of the same file and side within {} lines, or dropped, and the reply's warnings name each one with the valid hunks. Verdict hints and suggested comments are never posted. Example: {}", mast_proto::REVIEW_REANCHOR_LINES, mast_proto::agent_tools::REVIEW_PUBLISH_EXAMPLE)),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prUrl": { "type": "string", "description": "Use prUrl with headSha and review.pr, or supply target." },
                    "headSha": { "type": "string", "description": "Full reviewed head commit SHA; required with prUrl. Alternatively supply target." },
                    "target": review_target_schema(),
                    "review": review_schema()
                },
                "required": ["review"]
            }),
        },
        ToolDef {
            name: agent_tool_names::REVIEW_GET,
            description: "Read this chat's published review, or null. Select with prUrl or target; omit both for the latest review.",
            input_schema: json!({ "type": "object", "properties": { "prUrl": { "type": "string" }, "target": review_target_schema() } }),
        },
    ]
}

fn review_target_schema() -> Value {
    json!({"type": "object", "description": "Alternative to prUrl and headSha. Fields depend on kind.", "properties": {
        "kind": {"type": "string", "enum": ["pr", "branch"], "description": "Required for both target kinds."},
        "repo": {"type": "string", "description": "Required for pr; for branch, supply repo or checkoutPath when publishing."},
        "number": {"type": "integer", "minimum": 0, "description": "Required for pr."},
        "headSha": {"type": "string", "description": "Full head commit SHA; required for both kinds."},
        "baseSha": {"type": "string", "description": "Required for pr; for branch publishing supply baseSha or baseRef."},
        "baseRef": {"type": "string", "description": "For branch publishing, an alternative to baseSha."},
        "checkoutPath": {"type": "string", "description": "For branch publishing, an alternative to repo."},
        "checkout": {"type": "string", "description": "For branch, alias for checkoutPath."},
        "branch": {"type": "string", "description": "Optional branch name for branch targets."}
    }})
}

fn review_schema() -> Value {
    let anchor = json!({"type": "object", "properties": {
        "file": {"type": "string"}, "side": {"type": "string", "enum": ["left", "right"]},
        "startLine": {"type": "integer", "minimum": 0}, "endLine": {"type": "integer", "minimum": 0},
        "hunkHash": {"type": "string"}
    }, "required": ["file", "side", "startLine", "endLine"]});
    json!({"type": "object", "properties": {
        "schema": {"type": "string", "enum": ["mast.review/v1"]},
        "pr": {"type": "object", "properties": {"repo": {"type": "string"}, "number": {"type": "integer", "minimum": 0}, "headSha": {"type": "string"}, "baseSha": {"type": "string"}}, "required": ["repo", "number", "headSha", "baseSha"]},
        "summary": {"type": "string", "description": "One string of 3–8 lines separated by newlines; an array is refused."}, "verdictHint": {"type": "string"},
        "steps": {"type": "array", "items": {"type": "object", "properties": {
            "id": {"type": "string"}, "title": {"type": "string"}, "file": {"type": "string"},
            "hunks": {"type": "array", "items": {"type": "object", "properties": {"newStart": {"type": "integer", "minimum": 0}, "newEnd": {"type": "integer", "minimum": 0}, "hunkHash": {"type": "string"}}, "required": ["newStart", "newEnd"]}},
            "what": {"type": "string"}, "why": {"type": "string"}, "risk": {"type": "string", "enum": ["none", "low", "med", "high"]}, "riskNote": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}, "group": {"type": "string"}
        }, "required": ["id", "title", "file", "hunks", "what", "why", "risk", "riskNote", "tags"]}},
        "highlights": {"type": "array", "items": {"type": "object", "properties": {"kind": {"type": "string", "enum": ["risk", "missing-tests", "behaviour-change", "security", "migration", "perf", "style"]}, "severity": {"type": "string"}, "text": {"type": "string"}, "anchor": anchor}, "required": ["kind", "severity", "text", "anchor"]}},
        "questions": {"type": "array", "description": "Questions as strings or objects with question or text fields.", "items": {}},
        "suggestedComments": {"type": "array", "items": {"type": "object", "properties": {"id": {"type": "string", "description": "Stable identifier across review revisions."}, "anchor": anchor, "body": {"type": "string"}, "severity": {"type": "string"}, "suggestion": {"type": "string"}}, "required": ["anchor", "body", "severity"]}}
    }, "required": ["schema", "summary", "steps", "highlights", "questions", "suggestedComments"],
       "description": "With prUrl, pr is required. With target, Mast supplies pr when omitted."})
}

/// Chat diff target tools (agent mode only; `m0-contract.md`, "Amendment:
/// chat diff targets"). The engine binds for the calling Chat only.
pub(super) const DIFF_TARGET_TOOLS: [&str; 1] = [agent_tool_names::BIND_CHAT_WORKTREE];

pub(super) fn diff_target_catalog() -> Vec<ToolDef> {
    vec![ToolDef {
        name: agent_tool_names::BIND_CHAT_WORKTREE,
        description: "Tell Mast which git worktree this chat is working in, so the Changes pane shows that worktree instead of the folder the chat started in. Call it right after `git worktree add` (including worktrees of a submodule such as flagship, created under `.worktrees/`), and again when you resume an existing worktree for this chat's work. Call it once per worktree: a chat that works in several submodules binds each one. It only records the path; it does not create, switch, or modify anything. Pass the worktree's absolute top-level path (the output of `git rev-parse --show-toplevel` inside it); it must be a worktree of this chat's repository or of one of its submodules. Required: path. Optional: idempotencyKey (not needed: binding the same path again just re-selects it).",
        input_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path of the worktree's top-level folder." },
                "idempotencyKey": optional_idempotency_key_schema()
            },
            "required": ["path"]
        }),
    }]
}

pub(super) fn friction_catalog() -> Vec<ToolDef> {
    let links = work_outline_catalog()
        .into_iter()
        .find(|def| def.name == agent_tool_names::CREATE_USER_ACTION_REQUEST)
        .expect("request tool")
        .input_schema["properties"]["links"]
        .clone();
    vec![
        ToolDef {
            name: agent_tool_names::REPORT_FRICTION,
            description: "Record a bug, failed tool call, permission issue, environment problem, workflow issue, or documentation issue. Mast fills provenance and groups matching reports within the Space.",
            input_schema: json!({"type":"object", "properties": {
                "kind":{"type":"string","enum":["bug","tool_failure","permission","environment","workflow","docs"]},
                "summary":{"type":"string","maxLength":140}, "whatHappened":{"type":"string"},
                "workaround":{"type":"string"}, "suggestion":{"type":"string"},
                "approval":{"type":"object","properties":{"command":{"type":"string"},"why":{"type":"string"}},"required":["command","why"]},
                "severity":{"type":"string","enum":["low","medium","high"]},
                "links":links
            }, "required":["kind","summary","whatHappened"]}),
        },
        ToolDef {
            name: agent_tool_names::LIST_FRICTION,
            description: "List grouped friction reports for this Space, including occurrence counts. Set scope to allSpaces to include Mast friction from other Spaces when the user grants access in Space settings. Filter by kind, status, or last-seen timestamp (milliseconds since epoch). Newest first, 25 per call by default (`limit` up to 500; `total`/`omitted` say what was left out), long text cut to 300 characters (`whatHappenedTruncated`) and no occurrence history unless `full: true`.",
            input_schema: json!({"type":"object", "properties": {
                "scope":{"type":"string","enum":["space","allSpaces"]},
                "kind":{"type":"string","enum":["bug","tool_failure","permission","environment","workflow","docs"]},
                "status":{"type":"string","enum":["open","dismissed","promoted"]},
                "since":{"type":"integer"}, "limit":{"type":"integer","minimum":1,"maximum":500}, "full":{"type":"boolean"}
            }}),
        },
        ToolDef {
            name: agent_tool_names::DISMISS_FRICTION,
            description: "Dismiss a Space friction report with a reason, for orchestrator and admin chats.",
            input_schema: json!({"type":"object", "properties": {"id":{"type":"string"}, "reason":{"type":"string","maxLength":1000}}, "required":["id","reason"]}),
        },
        ToolDef {
            name: "build_enqueue",
            description: "Queue a validated build argv; unmatched Space rules require approval.",
            input_schema: json!({"type":"object","properties":{"idempotencyKey":{"type":"string"},"argv":{"type":"array","items":{"type":"string"}},"cwd":{"type":"string"},"headSha":{"type":"string"},"host":{"type":"string"},"label":{"type":"string"},"wake":{"type":"boolean"},"integration":{"type":"boolean"}},"required":["argv"]}),
        },
        ToolDef {
            name: "build_status", description: "Read a build job's state and queue position.",
            input_schema: json!({"type":"object","properties":{"jobId":{"type":"string"}},"required":["jobId"]}),
        },
        ToolDef {
            name: "build_list", description: "List build jobs visible to this chat.",
            input_schema: json!({"type":"object","properties":{"activeOnly":{"type":"boolean"},"limit":{"type":"integer"}}}),
        },
        ToolDef {
            name: "build_wait", description: "Register a wake when a build job finishes.",
            input_schema: json!({"type":"object","properties":{"jobId":{"type":"string"}},"required":["jobId"]}),
        },
        ToolDef {
            name: "build_log", description: "Read a bounded positional slice of a build log.",
            input_schema: json!({"type":"object","properties":{"jobId":{"type":"string"},"offset":{"type":"integer","minimum":0},"maxBytes":{"type":"integer","minimum":1}},"required":["jobId"]}),
        },
        ToolDef {
            name: "build_cancel", description: "Cancel a build job this chat owns.",
            input_schema: json!({"type":"object","properties":{"jobId":{"type":"string"}},"required":["jobId"]}),
        },
        ToolDef {
            name: agent_tool_names::RUN_COMMAND,
            description: "Start a long command (a test suite, build or preview) on the engine, or attach to it by repeating an `idempotencyKey` this chat already used; omitted, a fresh key is made and returned. Returns at once with the run's log path. When the command exits, the engine wakes this chat exactly once with the exit code, the log path and a short failure summary, so end your turn instead of polling. Only commands the user's permission rules allow run, unless the chat auto-approves or its harness never asks for approval (Cursor), where any command not denied by a rule runs; a read-only chat is refused. To wait for a job on another host, run `scripts/remote-cargo.sh wait <host> <name> <minutes>` (or `ssh`) here: the wake carries the trimmed result, and a timeout (exit 124) or ssh failure (255) is explained in a Note. A chat may have four commands running at once. Use `command_status` for the current state. Output goes to the log file, not the chat (capped: older output is rotated out of very long logs).",
            input_schema: json!({"type":"object", "properties": {
                "idempotencyKey":{"type":"string"}, "command":{"type":"string"}, "cwd":{"type":"string"}
            }, "required":["command"]}),
        },
        ToolDef {
            name: agent_tool_names::COMMAND_STATUS,
            description: "State (running, exited, interrupted) of a `run_command` run started by this chat, with exit code, log path and the failure summary once it has exited.",
            input_schema: json!({"type":"object", "properties": {"idempotencyKey":{"type":"string"}}, "required":["idempotencyKey"]}),
        },
        ToolDef {
            name: agent_tool_names::PEER_COMMAND_STATUS,
            description: "Recover the state, exit code and bounded log tail of a command started with run_command by your runner on a saved paired device. Pass the pairing name, the runner's chat id and the exact idempotencyKey from its handoff. The pairing must have created the runner with this chat as its parent.",
            input_schema: json!({"type":"object", "properties": {
                "peer":{"type":"string"}, "chatId":{"type":"string"}, "idempotencyKey":{"type":"string"}
            }, "required":["peer","chatId","idempotencyKey"], "additionalProperties":false}),
        },
        ToolDef {
            name: agent_tool_names::AWAIT_BACKGROUND,
            description: "Declare that you are ending your turn to wait on background work Mast cannot see, such as a background build or a subagent, so Mast does not send auto-continue nudges. Holds for at most `maxMinutes` (1-60) and ends at your next turn, however it starts. Prefer `run_command` for commands. A wait that never ends still shows as stalled.",
            input_schema: json!({"type":"object", "properties": {"reason":{"type":"string"}, "maxMinutes":{"type":"integer","minimum":1,"maximum":60}}, "required":["reason","maxMinutes"]}),
        },
    ]
}

/// The branch-transfer tools of a server that proxies a paired device.
pub(crate) fn peer_catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "peer_push_branch",
            description: "Send a local branch to this paired device over the peer link (no SSH): it is filed as `peer/<peer>/<branch>` in the repository of one of its Spaces, with a worktree Mast creates for it. A branch someone has checked out is never overwritten. Returns `worktreePath` and `peerBranch`: start the worker there with create_chat (project, cwd = worktreePath, branch = peerBranch, parent = your own chat id), then bring its commits back with peer_fetch_branch. The device needs the `base` commit; omit `base` to send the whole history.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Absolute path of the repository on this machine." },
                    "branch": { "type": "string", "description": "Local branch to send, a plain name such as feature/x." },
                    "project": { "type": "string", "description": "The device's Space (id, path or name) whose repository receives it; see list_projects on this server." },
                    "base": { "type": "string", "description": "A revision the device already has, for example the branch both machines track; only commits after it are sent." }
                },
                "required": ["repo", "branch", "project"]
            }),
        },
        ToolDef {
            name: "peer_fetch_branch",
            description: "Fetch the commits a worker made on a branch sent with peer_push_branch into a local branch, over the peer link. Nothing is merged: review the local branch yourself. Pass `base` (the `head` peer_push_branch returned) so only new commits travel. The local branch (default `peer/<branch>`) is never one that is checked out, and never moves to unrelated history unless `force` is set.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Absolute path of the repository on this machine." },
                    "branch": { "type": "string", "description": "The branch name used with peer_push_branch." },
                    "project": { "type": "string", "description": "The device's Space the branch was sent to." },
                    "base": { "type": "string", "description": "A commit you already have on the branch, normally the `head` from peer_push_branch." },
                    "into": { "type": "string", "description": "Local branch to receive the commits; default peer/<branch>." },
                    "force": { "type": "boolean", "default": false, "description": "Let `into` move to commits that do not descend from it." }
                },
                "required": ["repo", "branch", "project"]
            }),
        },
    ]
}

/// The directive ledger tools: role catalogs only, never the Verifier's.
/// Descriptions stay short; `docs/mcp.md` has the details.
pub(super) fn directive_catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: agent_tool_names::DIRECTIVE_PROPOSE,
            description: "Record a user's focus, task, override or decision. Cite sourceMessageId; supersedes: ids it replaces; overrides: {instructionId|quote}.",
            input_schema: json!({"type":"object","properties":{
                "text":{"type":"string","maxLength":400},
                "kind":{"type":"string","enum":["focus","task","override","decision"]},
                "topic":{"type":"string","maxLength":64,"description":"Lowercase slug (a-z, 0-9, . _ -) such as cargo.slots."},
                "scope":{"type":"string","enum":["project","item","spaceRoot"]},
                "target":{"type":"string","description":"Managers: a work item below your project whose set gets it."},
                "keepHere":{"type":"boolean"},
                "routingReason":{"type":"string"},
                "overrides":{"type":"object"},
                "sourceMessageId":{"type":"string"},
                "sourceExcerpt":{"type":"string"},
                "supersedes":{"type":"array","items":{"type":"string"}},
                "coexists":{"type":"boolean"},
                "idempotencyKey":{"type":"string"}
            },"required":["text"]}),
        },
        ToolDef {
            name: agent_tool_names::DIRECTIVE_LIST,
            description: "Directives for your item; status retired or all adds retired ones.",
            input_schema: json!({"type":"object","properties":{
                "status":{"type":"string","enum":["current","retired","all"]},
                "topic":{"type":"string"},
                "workItemId":{"type":"string"},
                "includeRouted":{"type":"boolean"}
            }}),
        },
        ToolDef {
            name: agent_tool_names::DIRECTIVE_ROUTE_PROPOSE,
            description: "Managers: propose moving a directive into a sub-project's set. It stays in force until David answers Move or Keep here.",
            input_schema: json!({"type":"object","properties":{
                "directive":{"type":"string"},
                "target":{"type":"string"},
                "reason":{"type":"string"},
                "idempotencyKey":{"type":"string"}
            },"required":["directive","target","reason"]}),
        },
        ToolDef {
            name: agent_tool_names::DIRECTIVE_LIFETIME_GET,
            description: "How long new directives last here: the lifetime at item, Space and global level and which one applies.",
            input_schema: json!({"type":"object","properties":{
                "workItemId":{"type":"string"}
            }}),
        },
        ToolDef {
            name: agent_tool_names::DIRECTIVE_LIFETIME_SET,
            description: "Set or clear the directive lifetime (1 h to 90 d) at global, space or item level. Only when David asked: cite sourceMessageId.",
            input_schema: json!({"type":"object","properties":{
                "level":{"type":"string","enum":["global","space","item"]},
                "workItemId":{"type":"string"},
                "days":{"type":"integer"},
                "hours":{"type":"integer"},
                "clear":{"type":"boolean"},
                "sourceMessageId":{"type":"string"},
                "sourceExcerpt":{"type":"string"},
                "idempotencyKey":{"type":"string"}
            },"required":["level","sourceMessageId","idempotencyKey"]}),
        },
        ToolDef {
            name: agent_tool_names::DIRECTIVE_RECORD_COPY,
            description: "Record where you copied a directive's text so it can be retired later.",
            input_schema: json!({"type":"object","properties":{
                "directiveId":{"type":"string"},
                "kind":{"type":"string","enum":["instruction","claudeMemory","artifact","repoDoc","chatPacket"]},
                "locator":{"type":"string"},
                "hash":{"type":"string"},
                "idempotencyKey":{"type":"string"}
            },"required":["directiveId","kind","locator"]}),
        },
    ]
}

/// Import Agents Files (T9): the import worker's one tool. Listed to that
/// worker only (`AgentRoleProfile::AgentsImport`).
pub(super) fn agents_import_catalog() -> Vec<ToolDef> {
    vec![ToolDef {
        name: agent_tool_names::IMPORT_PROPOSE,
        description: "Propose one listed clause of an agents file, condensed. Cite path, startLine, endLine and contentHash exactly as listed.",
        input_schema: json!({"type":"object","properties":{
            "path":{"type":"string"},
            "startLine":{"type":"integer"},
            "endLine":{"type":"integer"},
            "contentHash":{"type":"string"},
            "target":{"type":"string","enum":["mastGlobal","spaceInstruction","directive","userSkill","userHook"]},
            "directiveKind":{"type":"string","enum":["focus","task","decision"]},
            "text":{"type":"string"},
            "idempotencyKey":{"type":"string"}
        },"required":["path","startLine","endLine","contentHash","target","text"]}),
    }]
}

/// Approved-build recovery. The verdict tool is listed to Workers (a reviewer on a Worker's item
/// has that profile) and to Verifiers, and refused by the engine for anyone but the reviewer
/// Mast started; the control tool is for Managers and is in neither catalog.
pub(super) fn approved_build_catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: agent_tool_names::APPROVED_BUILD_VERDICT,
            description: "Reviewers: record your verdict on the full 40-hex commit, so an approval builds after a restart.",
            input_schema: json!({"type":"object","properties":{
                "sha":{"type":"string"},
                "approved":{"type":"boolean"}
            },"required":["sha","approved"]}),
        },
        ToolDef {
            name: agent_tool_names::APPROVED_BUILD_CONTROL,
            description: "Managers: freeze the suite approved builds run for an item, retry a finished build, or withdraw one not yet queued.",
            input_schema: json!({"type":"object","properties":{
                "action":{"type":"string","enum":["freeze","retry","withdraw"]},
                "item":{"type":"string"},
                "suiteId":{"type":"string"},
                "argv":{"type":"array","items":{"type":"string"}},
                "host":{"type":"string"},
                "timeoutSecs":{"type":"integer"},
                "sha":{"type":"string"},
                "idempotencyKey":{"type":"string"}
            },"required":["action","item"]}),
        },
    ]
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum ToolCatalogProfile {
    #[default]
    Full,
    Compact,
}

const WORKER_TOOLS: [&str; 28] = mast_proto::context_slice::WORKER_TOOL_NAMES;

pub(crate) fn worker_catalog(role: Option<AgentRoleProfile>) -> bool {
    role == Some(AgentRoleProfile::Worker)
}

pub(crate) fn tool_visible(role: Option<AgentRoleProfile>, name: &str) -> bool {
    if role == Some(AgentRoleProfile::Verifier) {
        return mast_proto::context_slice::VERIFIER_TOOL_NAMES.contains(&name);
    }
    if role == Some(AgentRoleProfile::AgentsImport) {
        return mast_proto::context_slice::AGENTS_IMPORT_TOOL_NAMES.contains(&name);
    }
    match name {
        // The import worker's tool; no other role sees it.
        agent_tool_names::IMPORT_PROPOSE => false,
        // Declared once in `work_outline_catalog`; visible to coordinators only.
        "quota_status" => matches!(
            role,
            Some(AgentRoleProfile::Manager | AgentRoleProfile::Lead | AgentRoleProfile::Coordinator)
        ),
        // Orchestrators move workers; a Worker or Verifier never sees it.
        agent_tool_names::SWAP_WORKER => matches!(
            role,
            Some(AgentRoleProfile::Manager | AgentRoleProfile::Lead | AgentRoleProfile::Coordinator)
        ),
        // Worker and Verifier sets only; coordinators read the whole plan.
        agent_tool_names::CONTEXT_READ_SLICE => !matches!(
            role,
            Some(
                AgentRoleProfile::Manager
                    | AgentRoleProfile::Lead
                    | AgentRoleProfile::Coordinator
                    | AgentRoleProfile::Admin
                    | AgentRoleProfile::SpaceManager
            )
        ),
        // R11: every role reads the lifetime. Workers (and so reviewers),
        // Verifiers, Leads, Managers and Coordinators have this tool; the
        // plain (no-role) and Admin catalogs sit at the Antigravity total
        // budget, so they read it from `directive_list` (its `lifetime`).
        // D3: only a Manager or Coordinator sets it (the engine checks the
        // role and that the cited message asks for that level and value).
        agent_tool_names::DIRECTIVE_LIFETIME_GET => matches!(
            role,
            Some(
                AgentRoleProfile::Worker
                    | AgentRoleProfile::Lead
                    | AgentRoleProfile::Manager
                    | AgentRoleProfile::Coordinator
            )
        ),
        agent_tool_names::DIRECTIVE_LIFETIME_SET => matches!(
            role,
            Some(AgentRoleProfile::Manager | AgentRoleProfile::Coordinator)
        ),
        // T16: only a Manager routes directives (the engine checks it holds
        // the role of a project above the target); kept out of the plain and
        // Admin catalogs for the Antigravity budget.
        agent_tool_names::DIRECTIVE_ROUTE_PROPOSE => matches!(role, Some(AgentRoleProfile::Manager)),
        _ if worker_catalog(role) => WORKER_TOOLS.contains(&name),
        name if matches!(
            role,
            Some(AgentRoleProfile::Lead | AgentRoleProfile::Manager | AgentRoleProfile::Coordinator)
        ) =>
        {
            name != mast_proto::mast_management::TOOL
                && name != agent_tool_names::ADMIN
                && !name.starts_with("work_outline_workflow_pack_")
        }
        _ => true,
    }
}

impl ToolCatalogProfile {
    pub(crate) fn shape(self, tool: &mut ToolDef) {
        if !matches!(self, Self::Compact) {
            return;
        }
        match tool.name {
            "list_chats" => {
                tool.description = "List chats (default own Space) with device, model, status and session url. Link as [title](url).";
            }
            "hand_off_orchestrator" => {
                tool.description = "Start a successor on this item (or sourceChat's) transferring workers and wakes. Needs summary, idempotencyKey; hand off last.";
            }
            agent_tool_names::SWAP_WORKER => {
                tool.description = "Move a worker chat to another harness, model or account on its item, checkpointing first. Needs chat.";
            }
            "create_chat" => {
                tool.description = "Start or reuse a child chat. With workItemId, pass prompt, omit cwd/branch; newChat skips reuse. Ask by default; autoApprove needs Auto.";
            }
            "read_chat" => {
                tool.description = "Read the newest 6 messages (up to ~48 KB; offset: nextOffset pages back). Own, child, subtree, project and handoff chats.";
            }
            "send_message" => {
                tool.description = "Message a non-parent chat (report_to_parent for your parent). mode auto|run|queue|steer; wait collects the reply; holdUntilWork holds a note.";
            }
            "report_to_parent" => {
                tool.description = "Report to parent in at most 5 lines (STATUS/RESULT/NEXT). completion (testedSha, evidence) starts review. finalHandback uses assignmentGeneration + idempotencyKey.";
            }
            "wait_for_turn" => {
                tool.description = "Wait for a turn (max 1500 s, then stillRunning). Returns status, pendingInput and the last message's final 2,000 chars.";
            }
            "respond_to_input" => {
                tool.description = "Answer a pending question on a child or project chat (option labels or free text). Omit question_id for a single question.";
            }
            "archive_chat" => {
                tool.description = "Archive (archived=false restores) a child, project worker or Space chat (admin). Non-archivable workers need force=true, reason.";
            }
            "model_stats" => {
                tool.description = "Read-only model-fit ledger stats: runs, outcomes, terminal_attempts, and per-launch_role token and cost totals.";
            }
            "refetch_pricing" => {
                tool.description = "Refresh the cached LiteLLM model price list now; failed fetches keep previous prices.";
            }
            agent_tool_names::READ_CURRENT => {
                tool.description = "Read your work item, status, effective instructions and open user action requests. Returns null if unassigned.";
            }
            agent_tool_names::READ_SUBTREE => {
                tool.description = "Read your item (or workItemId) and descendants with chats and open requests. includeCompleted=true adds completed subtrees.";
            }
            agent_tool_names::HEALTH => {
                tool.description = "Read-only cleanup checks for your work item or a descendant using cached Linear and PR facts.";
            }
            agent_tool_names::WORK_QUEUE_READ => {
                tool.description = "Read your project's work queue order, entry states, waiting reasons and pause state (Manager/admin only).";
            }
            agent_tool_names::WORK_QUEUE_SET => {
                tool.description = "Update work queue (Manager/admin): place, remove, prerequisites, completion (reported|landed), offload (reason, waitingUntil), resume.";
            }
            agent_tool_names::WORK_QUEUE_PAUSE => {
                tool.description = "Pause/resume project work-queue auto-start (Manager/admin; Manager gives reason).";
            }
            agent_tool_names::MERGE_QUEUE_ARM => {
                tool.description = "Arm or disarm auto-landing onto mast/int/<project>/<lead> (Manager only). Arming needs buildArgv, expectedGeneration.";
            }
            agent_tool_names::SPEC_LOOP => {
                tool.description = "Manager/admin: start, stop or status of the project spec loop (S0-S7).";
                if let Some(properties) = tool.input_schema["properties"].as_object_mut() {
                    for property in properties.values_mut() {
                        if let Some(property) = property.as_object_mut() {
                            property.remove("description");
                        }
                    }
                }
            }
            agent_tool_names::LIVING_DOC_REGISTER => {
                tool.description = "Register/unregister a project Living Doc, link plan REQ ids (Manager/Lead/admin); op exempt (commit, reason) excuses a land.";
                // The compact catalog is size-bound: the property names say enough.
                if let Some(properties) = tool.input_schema["properties"].as_object_mut() {
                    for property in properties.values_mut() {
                        if let Some(object) = property.as_object_mut() {
                            object.remove("description");
                        }
                    }
                }
            }
            agent_tool_names::CREATE_CHILD => {
                tool.description = "Create a work item under parentWorkItemId (default: project worker destination or your item). Needs title.";
            }
            agent_tool_names::LINK => {
                tool.description = "Attach a Linear issue, Linear project or GitHub PR to your work item or a descendant (offline).";
            }
            agent_tool_names::EXTERNAL_RUN_UPSERT => {
                tool.description = "Record an external run (e.g. Codespace) by (workItemId, runTag). expectedAlive=false or outcome ends it; reopen resumes.";
            }
            agent_tool_names::EXTERNAL_RUN_LIST => {
                tool.description = "List external runs. observed=false omits observation and capacity; observed=\"full\" adds exit code, idle seconds.";
            }
            agent_tool_names::CODESPACE_TASK => {
                tool.description = "Run the Codespace playbook (launch, resume, inspect, stop, cleanup); mode requestApproval, execute or status. launch/resume need scope.";
            }
            agent_tool_names::ASSOCIATE_CURRENT_CHAT => {
                tool.description = "Associate this chat with a work item (workItemId, optional idempotencyKey).";
            }
            agent_tool_names::SET_STATUS => {
                tool.description = "Set item status (active|completed) or waitingUntil (epoch ms)/waitingReason (null clears).";
            }
            agent_tool_names::CREATE_USER_ACTION_REQUEST => {
                tool.description = "Raise a Required Action when blocked: one-line request, detail, dedupeKey, optional kind/options/links/facts.";
                tool.input_schema["properties"]["links"]["items"]["properties"]["target"] = json!({"type": "object"});
            }
            agent_tool_names::GET_USER_ACTION_REQUEST => {
                tool.description = "Read a Required Action in your scope with kind and resolution (requestId or 6+ char prefix).";
            }
            agent_tool_names::RESOLVE_USER_ACTION_REQUEST => {
                tool.description = "Resolve an open Required Action (userActionRequestId, resolution, outcome). A chat answer: use answer_user_action_request.";
            }
            agent_tool_names::ANSWER_USER_ACTION_REQUEST => {
                tool.description = "Forward the user's chat message (userMessageId from read_chat) as the answer to a Required Action (requestId).";
            }
            agent_tool_names::APPLY_CONTAINER_TEMPLATE => {
                tool.description = "Apply a container's child template to workItemId (or its children), creating missing sub-items by title.";
            }
            agent_tool_names::PROPOSE_INSTRUCTION => {
                tool.description = "Propose an instruction add/edit/remove for user review (target item|parent|spaceRoot|childTemplate|mastGlobal). add/edit need text.";
            }
            agent_tool_names::PROPOSE_APPROVAL_RULE => {
                tool.description = "Propose a command approval rule for user review via a Required Action; never enables a rule.";
            }
            agent_tool_names::ADMIN => {
                tool.description = "Admin/Manager batch outline tool: read:true inspects; steps[] (dryRun previews; >10 steps returns confirmToken). Needs idempotencyKey.";
            }
            agent_tool_names::WORKFLOW_PACK_EXPORT => {
                tool.description = "Admin only: export Space instructions and templates as a workflow pack (mode share|full).";
            }
            agent_tool_names::WORKFLOW_PACK_PREVIEW_IMPORT => {
                tool.description = "Admin only: preview importing a workflow pack file at path; returns previewId, scopes and template conflicts.";
            }
            agent_tool_names::WORKFLOW_PACK_APPLY => {
                tool.description = "Admin only: apply previewId atomically with conflict resolutions (skip|append|replace); returns receiptId.";
            }
            agent_tool_names::WORKFLOW_PACK_UNDO => {
                tool.description = "Admin only: undo a workflow pack import by receiptId if untouched since apply.";
            }
            agent_tool_names::ARTIFACT_PUBLISH => {
                tool.description = "Publish a file (or Manager status content) as an artifact; link mast-artifact:<id>. pinAsPlan pins; addressedComments resolves comments.";
            }
            agent_tool_names::ARTIFACT_GET_PLAN => {
                tool.description = "Read your item's pinned plan (else nearest ancestor's), answers, comments, picked options, livingDocs. Call at chat start.";
            }
            agent_tool_names::ARTIFACT_GET_DECISIONS => {
                tool.description = "Read sent decisions for a decision sheet (artifactId): row IDs, outcomes, notes and revisions.";
            }
            agent_tool_names::BRIEFING_READ => {
                tool.description = "Scheduled-task briefings, needYou count; kind=manager-status|edition. task: one; index:true: run times.";
            }
            agent_tool_names::ARTIFACT_RENDER_CHECK => {
                tool.description = "Check by artifactId or path after visual edits. Read warnings and open local screenshot paths. Report renderUnavailable.";
            }
            agent_tool_names::RUN_COMMAND => {
                tool.description = "Start an allowed long command (omit idempotencyKey for a fresh run) or attach by its idempotencyKey. Returns the log path; end the turn and Mast wakes you on exit. command_status checks state.";
            }
            agent_tool_names::COMMAND_STATUS => {
                tool.description = "Check state, exit code, log path and failure summary of a run_command started by this chat.";
            }
            agent_tool_names::BIND_CHAT_WORKTREE => {
                tool.description = "Call immediately after git worktree add and on resume. Pass the absolute git rev-parse --show-toplevel path once per repository or submodule worktree.";
            }
            agent_tool_names::REPORT_FRICTION => {
                tool.description = "Record a bug, tool, permission, environment, workflow, or docs friction report; Mast adds provenance and groups matches.";
                tool.input_schema["properties"]["links"]["items"]["properties"]["target"] = json!({"type": "object"});
            }
            agent_tool_names::LIST_FRICTION => {
                tool.description = "List grouped friction reports for this Space (or scope=allSpaces if allowed), filtered by kind, status, since, limit, full.";
            }
            agent_tool_names::PEER_COMMAND_STATUS => {
                tool.description = "Check state, exit code and log tail of a runner's run_command on paired device peer (chatId, idempotencyKey).";
            }
            agent_tool_names::AWAIT_BACKGROUND => {
                tool.description = "Tell Mast you are ending your turn to wait on external background work (reason, maxMinutes 1-60) to suppress auto-continue nudges.";
            }
            "peer_push_branch" => {
                tool.description = "Push local branch of repo to paired device Space project (optional base) as peer/<peer>/<branch> with a worktree.";
            }
            "peer_fetch_branch" => {
                tool.description = "Fetch commits from paired device branch into local branch (default peer/<branch>; pass base for new commits only).";
            }
            agent_tool_names::REVIEW_GET => {
                tool.description = "Read this chat's published review, or null. Select with prUrl or target (kind pr or branch, headSha, repo, base fields); omit both for the latest.";
            }
            agent_tool_names::REVIEW_PUBLISH => {
                // Names the step fields in one line instead of typing them in
                // the schema (per-tool budget); the first invalid call's error
                // carries the complete example (C29).
                tool.description = "Publish a mast.review/v1 review for target (or prUrl+headSha+review.pr). summary: one string. Steps need id, title, file, hunks[{newStart,newEnd}], what, why, risk, riskNote, tags. Off-diff anchors: warnings.";
                tool.input_schema["properties"]["review"] = json!({
                    "type": "object",
                    "properties": {
                        "schema": {"type": "string", "enum": ["mast.review/v1"]},
                        "pr": {"type": "object"},
                        "summary": {"type": "string"},
                        "steps": {"type": "array", "items": {"type": "object"}},
                        "highlights": {"type": "array", "items": {"type": "object"}},
                        "questions": {"type": "array", "items": {"type": "string"}},
                        "suggestedComments": {"type": "array", "items": {"type": "object"}},
                        "verdictHint": {"type": "string"}
                    },
                    "required": ["schema", "summary", "steps", "highlights", "questions", "suggestedComments"]
                });
            }
            mast_proto::mast_management::TOOL => {
                tool.description = "Personal assistant only: view/manage Mast across all Spaces (schedules, sessions, Spaces, devices, outline, settings). Call with {} for guide.";
                // The empty-call guide already provides the current method names.
                tool.input_schema["properties"]["method"] = json!({"type": "string"});
            }
            _ => {}
        }
        // The compact schema keeps `required` but loses every field description
        // and the `anyOf` alternatives, and the short descriptions above do not
        // always name what is required, so agents omitted fields (C09). Name
        // whatever the description does not already mention.
        let hint = required_hint(tool.description, &tool.input_schema);
        if !hint.is_empty() {
            tool.description = intern(format!("{} {hint}", tool.description));
        }
        // Strip nested schema descriptions across the whole compact catalog so
        // every role (including Lead, Manager and interactive/plain child chats)
        // stays well inside Antigravity's total MCP tool-declaration budget.
        normalize_schema(&mut tool.input_schema, true);
    }
}

/// Usage text for a tool without a [`mast_proto::agent_tools::USAGE`] entry,
/// in the same shape (`Usage of X:` / `required:` / `optional:` /
/// `example:`), built from its input schema: the required fields (and
/// `anyOf` alternatives), the optional ones, and a minimal example call with
/// a placeholder per required field.
pub(crate) fn schema_usage(tool: &str, schema: &Value) -> String {
    let names = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .map(|names| names.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default()
    };
    let required = names(&schema["required"]);
    let alternatives: Vec<Vec<String>> = schema["anyOf"]
        .as_array()
        .map(|alternatives| alternatives.iter().map(|a| names(&a["required"])).collect())
        .unwrap_or_default();
    let properties = schema["properties"].as_object();
    let optional: Vec<&str> = properties
        .map(|properties| {
            properties
                .keys()
                .map(String::as_str)
                .filter(|name| {
                    !required.iter().any(|r| r == name)
                        && !alternatives.iter().flatten().any(|r| r == name)
                })
                .collect()
        })
        .unwrap_or_default();
    let placeholder = |name: &str| -> Value {
        let field = properties.and_then(|p| p.get(name)).cloned().unwrap_or(Value::Null);
        if let Some(first) = field["enum"].as_array().and_then(|values| values.first()) {
            return first.clone();
        }
        match field["type"].as_str() {
            Some("integer" | "number") => json!(1),
            Some("boolean") => json!(true),
            Some("array") => json!([]),
            Some("object") => json!({}),
            _ => json!(format!("<{name}>")),
        }
    };
    let mut example = serde_json::Map::new();
    for name in required.iter().chain(alternatives.first().into_iter().flatten()) {
        example.insert(name.clone(), placeholder(name));
    }
    let mut required_text = if required.is_empty() { "none".to_owned() } else { required.join(", ") };
    if alternatives.len() > 1 {
        let groups: Vec<String> = alternatives.iter().map(|group| group.join(" + ")).collect();
        required_text.push_str(&format!("; one of: {}", groups.join(" | ")));
    }
    let optional_text = if optional.is_empty() { "none".to_owned() } else { optional.join(", ") };
    format!(
        "Usage of {tool}:\n  required: {required_text}\n  optional: {optional_text}\n  example: {}",
        Value::Object(example)
    )
}

/// `Required: a, b.` for the top-level required fields `description` does
/// not name, plus `One of: a | b.` for `anyOf` alternatives (which the
/// compact schema drops); empty when the description already names them all.
fn required_hint(description: &str, schema: &Value) -> String {
    let names = |value: Option<&Value>| -> Vec<String> {
        value
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default()
    };
    let mentioned = |name: &str| description.contains(name);
    let mut hint = String::new();
    let missing: Vec<String> = names(schema.get("required"))
        .into_iter()
        .filter(|name| !mentioned(name))
        .collect();
    if !missing.is_empty() {
        hint.push_str(&format!("Required: {}.", missing.join(", ")));
    }
    if let Some(alternatives) = schema.get("anyOf").and_then(Value::as_array) {
        let groups: Vec<String> = alternatives
            .iter()
            .map(|alternative| names(alternative.get("required")).join(" + "))
            .filter(|group| !group.is_empty())
            .collect();
        let all_named = groups
            .iter()
            .all(|group| group.split(" + ").all(mentioned));
        if groups.len() > 1 && !all_named {
            if !hint.is_empty() {
                hint.push(' ');
            }
            hint.push_str(&format!("One of: {}.", groups.join(" | ")));
        }
    }
    hint
}

/// A `'static` copy of a shaped description. The catalog is a fixed set,
/// so each distinct text is leaked once and reused on every `tools/list`.
fn intern(text: String) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static TEXTS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut texts = TEXTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&text) = texts.get(text.as_str()) {
        return text;
    }
    let text: &'static str = Box::leak(text.into_boxed_str());
    texts.insert(text);
    text
}

/// Flatten client-incompatible alternatives while keeping argument names and
/// common constraints. The engine still validates the original wire contract.
fn normalize_schema(schema: &mut Value, trim: bool) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if trim {
        object.remove("description");
    }
    // Conditional required lists are documented in the tool description.
    object.remove("anyOf");
    if object.get("type").is_some_and(Value::is_array) {
        // No portable single type represents a mixed or nullable value.
        object.remove("type");
    }
    if let Some(Value::Array(alternatives)) = object.remove("oneOf") {
        // Request-link targets share fields but require different subsets.
        if object.get("type").and_then(Value::as_str) == Some("object")
            && alternatives
                .iter()
                .all(|alternative| alternative.pointer("/properties/type/const").is_some())
        {
            let mut properties = serde_json::Map::new();
            let mut tags = Vec::new();
            for alternative in alternatives {
                if let Some(fields) = alternative["properties"].as_object() {
                    for (name, field) in fields {
                        if let Some(tag) = field.get("const") {
                            tags.push(tag.clone());
                        } else {
                            properties.insert(name.clone(), field.clone());
                        }
                    }
                }
            }
            properties.insert("type".into(), json!({"type": "string", "enum": tags}));
            if let Some(existing) = object.get_mut("properties").and_then(Value::as_object_mut) {
                for (name, schema) in properties {
                    existing.entry(name).or_insert(schema);
                }
            } else {
                object.insert("properties".into(), Value::Object(properties));
            }
            let required = object.entry("required").or_insert_with(|| json!([]));
            if let Some(required) = required.as_array_mut()
                && !required.contains(&json!("type"))
            {
                required.push(json!("type"));
            }
        }
    }
    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        for field in properties.values_mut() {
            normalize_schema(field, trim);
        }
    }
    if let Some(items) = object.get_mut("items") {
        if items.as_object().is_some_and(serde_json::Map::is_empty) {
            *items = json!({"type": "string"});
        } else {
            normalize_schema(items, trim);
        }
    }
}

#[cfg(test)]
mod retire_surface_tests {
    use super::*;

    /// IS-T4: dismissing a copy or an owed update, retiring one and importing
    /// directives are control-RPC actions. Agent tokens reach only the
    /// agent-tool path, so no tool in any catalog may expose them.
    #[test]
    fn catalog_has_no_tool_that_dismisses_retires_or_imports_directives() {
        let all: Vec<ToolDef> = [
            catalog(),
            work_outline_catalog(),
            artifact_catalog(),
            diff_target_catalog(),
            friction_catalog(),
            peer_catalog(),
            directive_catalog(),
        ]
        .concat();
        for tool in &all {
            for denied in ["dismiss_directive", "dismiss_owed", "import_directive", "retire_directive", "retire_copy"] {
                assert!(!tool.name.contains(denied), "{} exposes copy retirement", tool.name);
            }
        }
        assert!(all.iter().any(|t| t.name.contains("directive_record_copy")), "the test sees the directive tools");
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn schema_usage_names_required_fields_alternatives_and_an_example() {
        let schema = json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "count": { "type": "integer" },
                "mode": { "type": "string", "enum": ["auto", "run"] },
                "path": { "type": "string" },
                "content": { "type": "string" },
                "note": { "type": "string" }
            },
            "required": ["title", "count", "mode"],
            "anyOf": [{ "required": ["path"] }, { "required": ["content"] }]
        });
        let text = schema_usage("demo", &schema);
        assert!(text.starts_with("Usage of demo:\n  required: title, count, mode; one of: path | content\n"), "{text}");
        assert!(text.contains("\n  optional: note\n"), "{text}");
        let example: Value = serde_json::from_str(text.split("example: ").nth(1).unwrap()).unwrap();
        assert_eq!(example, json!({ "title": "<title>", "count": 1, "mode": "auto", "path": "<path>" }));
        let bare = schema_usage("bare", &json!({ "type": "object", "properties": {} }));
        assert_eq!(bare, "Usage of bare:\n  required: none\n  optional: none\n  example: {}");
    }

    #[test]
    fn the_required_hint_names_only_what_the_description_omits() {
        let schema = json!({
            "required": ["title", "note"],
            "anyOf": [{ "required": ["path"] }, { "required": ["content"] }]
        });
        assert_eq!(
            required_hint("Publish a file.", &schema),
            "Required: title, note. One of: path | content."
        );
        assert_eq!(
            required_hint("Publish path or content with a title and note.", &schema),
            ""
        );
        assert_eq!(required_hint("Give it a title.", &json!({ "required": ["title"] })), "");
        assert_eq!(required_hint("x", &json!({})), "");
        // Interned text is reused, not leaked again.
        assert!(std::ptr::eq(intern("same".into()), intern("same".into())));
    }
}
