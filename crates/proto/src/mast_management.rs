//! Assistant management uses the desktop RPC contracts, with an explicit catalog.
use serde_json::{Value, json};

pub const TOOL: &str = "mast_manage";

/// How every call is shaped, repeated in each `bad params` refusal.
pub const REQUEST_SHAPE: &str = "Call as {\"method\":\"<catalog key>\",\"params\":{...}}: method is a key of this guide (WorkOutlineMutate, ScheduledTasks, ...), params is that entry's params or one of its examples. operationId is a fresh UUID per change (the examples use one; never reuse a placeholder), reused only to retry the same change.";

/// Examples are real wire shapes. An empty tool call returns this guide before
/// making changes; the same catalog drives MCP discovery and engine dispatch.
pub fn operations() -> Value {
    let mutations = json!({"section":"sessions/spaces/sidebar/devices", "examples":[
        {"op":"renameChat", "chatId":"CHAT", "title":"New title"},
        {"op":"setChatArchived", "chatId":"CHAT", "archived":true},
        {"op":"deleteChat", "chatId":"CHAT"},
        {"op":"setChatAutoApprove", "chatId":"CHAT", "autoApprove":false},
        {"op":"setChatBranch", "chatId":"CHAT", "branch":"main"},
        {"op":"setChatCwd", "chatId":"CHAT", "cwd":"/path/to/checkout"},
        {"op":"setChatConfig", "chatId":"CHAT", "config":{"harness":"codex", "model":"MODEL", "sandbox":"workspace-write", "autoApprove":false}},
        {"op":"changeSidebarPin", "change":{"action":"section", "change":{"action":"create", "id":"GROUP", "name":"Group name"}}},
        {"op":"changeSidebarPin", "change":{"action":"section", "change":{"action":"assign", "sessionId":"CHAT", "sectionId":"GROUP"}}},
        {"op":"changeSidebarPin", "change":{"action":"section", "change":{"action":"assign", "sessionId":"CHAT", "sectionId":null}}},
        {"op":"changeSidebarPin", "change":{"action":"section", "change":{"action":"rename", "id":"GROUP", "name":"Renamed"}}},
        {"op":"changeSidebarPin", "change":{"action":"section", "change":{"action":"collapse", "id":"GROUP", "collapsed":true}}},
        {"op":"changeSidebarPin", "change":{"action":"section", "change":{"action":"delete", "id":"GROUP"}}},
        {"op":"changeSidebarPin", "change":{"action":"pin", "sessionId":"CHAT", "before":null, "after":null}},
        {"op":"changeSidebarPin", "change":{"action":"move", "sessionId":"CHAT", "before":"OTHER_CHAT", "after":null}},
        {"op":"changeSidebarPin", "change":{"action":"unpin", "sessionId":"CHAT"}},
        {"op":"createSpace", "spaceId":"SPACE", "deviceId":"DEVICE", "path":"/path", "name":"Project"},
        {"op":"renameSpace", "spaceId":"SPACE", "name":"Project"},
        {"op":"deleteSpace", "spaceId":"SPACE"},
        {"op":"renameDevice", "deviceId":"DEVICE", "name":"Laptop"}
    ]});
    let scheduled_tasks = json!({"section":"scheduled tasks", "notes":"List returns complete task drafts and revisions. Save replaces the entire draft; preserve fields you are not changing. Use expectedRevision from List (0 for a new task). Give every save/delete/run a unique operationId; reuse it only when retrying the same operation. RunNow triggers a fresh manual run even for a disabled task. History returns run snapshots and chat IDs.", "examples":[
        {"action":"list"},
        {"action":"history", "id":"TASK", "before":null},
        {"action":"save", "id":"TASK", "expectedRevision":1, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b", "draft":{"name":"Briefing", "prompt":"Summarize my day", "cwd":"/path", "spaceId":null, "config":{"harness":"codex", "model":"MODEL", "sandbox":"workspace-write", "autoApprove":false}, "schedule":{"type":"cron", "expression":"0 8 * * 1-5", "timezone":"America/New_York"}, "enabled":true, "graceMinutes":60, "cutoverConfirmed":false}},
        {"action":"runNow", "id":"TASK", "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
        {"action":"delete", "id":"TASK", "expectedRevision":1, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
        {"action":"preview", "schedule":{"type":"once", "at":1794488400000_i64}},
        {"action":"cleanup", "mode":"preview"},
        {"action":"cleanup", "mode":"apply", "expectedChatIds":["CONFIRMED_CHAT"]}
    ]});
    let mut catalog = json!({
        "WatchChats": {"section":"sessions", "params":{}},
        "WatchSessions": {"section":"sessions", "params":{}},
        "WatchDevices": {"section":"devices", "params":{}},
        "WatchSpaces": {"section":"spaces", "params":{}},
        "WatchSidebarPreferences": {"section":"sidebar", "params":{}},
        "Mutate": mutations,
        "ScheduledTasks": scheduled_tasks,
        // Reads only until `briefing-v1` is advertised: writes are refused
        // (BRIEFING_NOT_ENABLED). Add setSettings / setBinding back then.
        "Briefing": {"section":"daily briefing", "notes":"Read the settings of the Global briefing or a Space's, and which tasks feed a briefing. Changing them is not available yet.", "examples":[
            {"action":"settings", "briefing":"space:SPACE"},
            {"action":"bindings", "briefing":"global"}
        ]},
        "WatchWorkOutline": {"section":"work outline", "params":{"spaceId":"SPACE"}},
        "WorkOutlineMutate": {"section":"work outline", "notes":"Uses desktop WorkOutlineMutation operations, across all Spaces. Every mutation needs operationId. Supports items, movement, descriptions, instructions, execution settings, templates, references and requests. setProjectCoordination requires a matching userMessageId in the outer call or opens a Required Action; retry the same operation after user approval. setManagerReadOnly with readOnly:false is refused for the project this chat is the Manager of; any other project can be changed. Directive operations (proposeDirective, reviewDirectives, recordDirectiveCopy, recordDirectiveSetRevision, expireDirective, setDirectiveAutoAccept) are refused here; propose with directive_propose and the user reviews. Shape: params carry op (the operation name, camelCase, e.g. createWorkItem, updateWorkItem, moveWorkItem, approveWorkItemInstructionProposal) beside its fields; createWorkItem needs spaceId, item operations need workItemId. updateWorkItem takes every change under changes (title, description, status, waitingUntil, waitingReason, inheritParentInstructions, ...); an unknown field is refused. Limits: title 256 characters, waitingReason 200, status active or completed, placement {type:first}, {type:last}, {type:before, siblingWorkItemId} or {type:after, siblingWorkItemId}. approveWorkItemInstructionProposal needs approvedText (the text to apply) except for a remove proposal.", "examples":[
            {"op":"createWorkItem", "spaceId":"SPACE", "title":"Title", "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
            {"op":"updateWorkItem", "workItemId":"ITEM", "changes":{"title":"New title", "description":"Details"}, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
            {"op":"moveWorkItem", "workItemId":"ITEM", "destinationParentWorkItemId":null, "placement":{"type":"last"}, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
            {"op":"setProjectCoordination", "workItemId":"PROJECT", "coordination":{"kind":"manager","delegate":true}, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
            {"op":"setManagerReadOnly", "workItemId":"PROJECT", "readOnly":false, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
            {"op":"approveWorkItemInstructionProposal", "proposalId":"PROPOSAL", "approvedText":"The instruction text to apply", "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"},
            {"op":"setManagerWorkerModel", "workItemId":"PROJECT", "workerModel":{"harness":"claude-code","model":"claude-opus-5-5"}, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"}
        ]},
        "AdoptManagerChat": {"section":"work outline", "notes":"Put an existing, ordinary chat into a project's vacant Manager slot; it keeps its transcript and gets Manager instructions on its next turn. Refused when the slot has a live holder (hand it off instead), the chat holds a role or is a worker, or the project is not a project. A retry with the same chat succeeds without change.", "params":{"projectItemId":"PROJECT", "chatId":"CHAT", "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"}},
        "SetSpaceManagerEnabled": {"section":"space manager", "notes":"Turn a Space's Space Manager on or off. On creates the role with no chat; Start runs a chat in it. Off clears the holder and keeps its history; refused while a hand-off is pending. Reuse operationId only to retry the same change.", "params":{"spaceId":"SPACE", "enabled":true, "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"}},
        "StartSpaceManager": {"section":"space manager", "notes":"Start a new read-only chat as the Space Manager of a Space whose Space Manager is on and has no chat. A retry with the same operationId finishes the same start.", "params":{"spaceId":"SPACE", "prompt":"Review the Space and report what needs attention.", "operationId":"6f1c2a9e-3b7d-4e58-9a10-2c4d5e6f7a8b"}},
        "WorkOutlineQuery": {"section":"work outline", "notes":"query is one of resolveEffectiveInstructions {workItemId}, compareInstructionRevisions {sourceRevisionId, targetRevisionId}, getInstructionRevision {revisionId}, resolveExecutionConfiguration {scope}. Read items with WatchWorkOutline {spaceId}.", "params":{"query":"resolveEffectiveInstructions", "workItemId":"ITEM"}},
        "ListProjectActions": {"section":"project actions", "params":{"spaceId":"SPACE"}},
        "UpsertProjectAction": {"section":"project actions", "params":{"spaceId":"SPACE", "actionId":null, "action":{"name":"Test", "command":"cargo test", "icon":"test"}}},
        "DeleteProjectAction": {"section":"project actions", "params":{"spaceId":"SPACE", "actionId":"ACTION"}},
        "GetWakeStatus": {"section":"session wake settings", "params":{"chatId":"CHAT"}},
        "SetWakeSettings": {"section":"session wake settings", "params":{"chatId":"CHAT", "settings":{}}},
        "WakeDeliverNow": {"section":"session wake settings", "params":{"chatId":"CHAT"}},
    });
    catalog.as_object_mut().unwrap().extend(json!({
        "RunProjectAction": {"section":"project actions", "params":{"spaceId":"SPACE", "chatId":"CHAT", "actionId":"ACTION", "cols":80, "rows":24}},
        "WatchArtifacts": {"section":"artifacts", "params":{"spaceId":"SPACE"}},
        "ArtifactContent": {"section":"artifacts", "params":{"artifactId":"ARTIFACT"}},
        "ArtifactPin": {"section":"artifacts", "params":{"artifactId":"ARTIFACT", "pinned":true}},
        "ArtifactRegister": {"section":"artifacts", "params":{"spaceId":"SPACE", "path":"/path/to/file", "title":"Title"}},
        "ArtifactAddComment": {"section":"artifacts", "params":{"artifactId":"ARTIFACT", "anchor":{"exact":"Quoted text"}, "text":"Comment"}},
        "ArtifactResolveComment": {"section":"artifacts", "params":{"artifactId":"ARTIFACT", "commentId":"COMMENT", "resolved":true}},
        "PrMyOpen": {"section":"pull requests", "params":{"spaceId":"SPACE"}},
        "PrReviewRequested": {"section":"pull requests", "params":{"spaceId":"SPACE"}},
        "PrReviewSyncNow": {"section":"pull requests", "params":{"spaceId":"SPACE"}},
        "LinearMyIssues": {"section":"Linear", "params":{}},
        "LinearMyProjects": {"section":"Linear", "params":{}},
        "LinearProjectIssues": {"section":"Linear", "params":{"projectId":"PROJECT"}},
        "GetPersonalAssistant": {"section":"personal assistant", "params":{}},
        "ListAgentAccounts": {"section":"agent accounts", "params":{}},
    }).as_object().unwrap().clone());
    catalog.as_object_mut().unwrap().extend(json!({
        "ListHarnesses": {"section":"agents", "params":{}},
        "ListModels": {"section":"agents", "params":{"harness":"codex"}},
        "SetHarnessEnabled": {"section":"agents", "params":{"harness":"codex", "enabled":true}},
        "GetTitleSettings": {"section":"title settings", "params":{}},
        "SetTitleSettings": {"section":"title settings", "notes":"Use the complete shape returned by GetTitleSettings."},
        "GetFrictionSettings": {"section":"friction", "params":{}},
        "SetFrictionSettings": {"section":"friction", "notes":"Use the complete shape returned by GetFrictionSettings."},
        "ListFrictionReports": {"section":"friction", "params":{"spaceId":"SPACE"}},
        "ChatLinkStatus": {"section":"session links", "params":{"chatId":"CHAT"}},
        "SetChatLink": {"section":"session links", "params":{"chatId":"CHAT", "kind":"pr", "value":"https://github.com/OWNER/REPO/pull/1"}}
    }).as_object().unwrap().clone());
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    /// IS-T4: dismissing a copy or an owed update and importing directives are
    /// the user's own actions; the assistant bridge acts as the user and
    /// re-enters `handle`, so none of them may be listed as an operation.
    #[test]
    fn the_assistant_cannot_reach_copy_retirement_or_import() {
        let guide = operations().to_string();
        for name in [
            "DismissDirectiveCopy",
            "DismissOwedUpdate",
            "ImportDirectives",
            "dismissDirectiveCopy",
            "retireDirectiveCopy",
        ] {
            assert!(!guide.contains(name), "{name} is listed as an assistant operation");
        }
    }

    /// IS-T3: the per-project review rule is the user's own setting. The
    /// sentence on `WorkOutlineMutate` names it only as refused; it has no
    /// example and no operation entry of its own.
    #[test]
    fn operations_list_none_of_the_new_ops() {
        let guide = operations();
        let catalog = guide.as_object().unwrap();
        assert!(!catalog.keys().any(|key| key.eq_ignore_ascii_case("SetDirectiveAutoAccept")));
        for example in guide["WorkOutlineMutate"]["examples"].as_array().unwrap() {
            assert_ne!(example["op"], "setDirectiveAutoAccept");
        }
        let notes = guide["WorkOutlineMutate"]["notes"].as_str().unwrap();
        assert!(notes.contains("setDirectiveAutoAccept) are refused here"));
    }

    /// F11: only the user's own UI or RPC skips the Space Manager's bulk
    /// confirmation; the assistant bridge cannot reach that setting.
    #[test]
    fn the_assistant_cannot_set_space_manager_bulk_confirmation() {
        let guide = operations();
        assert!(guide.get("SetSpaceManagerBulkConfirmation").is_none());
        assert!(!guide.to_string().contains("skipBulkConfirmation"));
        serde_json::from_value::<crate::SetSpaceManagerEnabledParams>(guide["SetSpaceManagerEnabled"]["params"].clone()).unwrap();
        serde_json::from_value::<crate::StartSpaceManagerParams>(guide["StartSpaceManager"]["params"].clone()).unwrap();
    }

    /// C16/C48: the guide states the request shape, uses a UUID for every
    /// operationId and shows approvedText on the approval example.
    #[test]
    fn the_guide_shows_real_operation_ids_and_the_approval_text() {
        let guide = operations();
        let text = guide.to_string();
        assert!(!text.contains("UNIQUE"), "placeholder operationId left in the guide");
        let mut ids = 0;
        for entry in guide.as_object().unwrap().values() {
            let examples = entry["examples"].as_array().into_iter().flatten();
            for value in examples.chain(std::iter::once(&entry["params"])) {
                if let Some(id) = value.get("operationId").and_then(serde_json::Value::as_str) {
                    assert!(uuid::Uuid::parse_str(id).is_ok(), "{id}");
                    ids += 1;
                }
            }
        }
        assert!(ids > 5, "{ids}");
        let approve = guide["WorkOutlineMutate"]["examples"].as_array().unwrap().iter()
            .find(|e| e["op"] == "approveWorkItemInstructionProposal")
            .expect("an approval example");
        assert!(approve["approvedText"].is_string());
        let notes = guide["WorkOutlineMutate"]["notes"].as_str().unwrap();
        assert!(notes.contains("approvedText") && notes.contains("waitingReason 200"), "{notes}");
        assert!(REQUEST_SHAPE.contains("UUID"));
    }

    #[test]
    fn guide_examples_match_the_desktop_contracts() {
        let guide = operations();
        for example in guide["ScheduledTasks"]["examples"].as_array().unwrap() {
            serde_json::from_value::<crate::ScheduledTasksRequest>(example.clone()).unwrap();
        }
        for example in guide["Briefing"]["examples"].as_array().unwrap() {
            serde_json::from_value::<crate::briefing::BriefingRequest>(example.clone()).unwrap();
        }
        for example in guide["WorkOutlineMutate"]["examples"].as_array().unwrap() {
            serde_json::from_value::<crate::WorkOutlineMutation>(example.clone()).unwrap();
        }
        serde_json::from_value::<crate::ProjectActionDraft>(
            guide["UpsertProjectAction"]["params"]["action"].clone(),
        )
        .unwrap();
        serde_json::from_value::<crate::ArtifactAddCommentParams>(
            guide["ArtifactAddComment"]["params"].clone(),
        )
        .unwrap();
        serde_json::from_value::<crate::ArtifactRegisterParams>(
            guide["ArtifactRegister"]["params"].clone(),
        )
        .unwrap();
        serde_json::from_value::<crate::SetWakeSettingsParams>(
            guide["SetWakeSettings"]["params"].clone(),
        )
        .unwrap();
    }
}
