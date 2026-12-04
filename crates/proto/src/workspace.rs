//! Workspace lifecycle types shared by the engine and its clients.

use serde::{Deserialize, Serialize};

/// The `QueueMessage` refusal for a `messageId` whose earlier send the host
/// rejected: nothing was delivered under that id, so it is neither replayed as
/// sent nor queued again. A caller matches this text to retry under a new id,
/// so the text is load-bearing: changing it breaks that client match.
pub const REJECTED_MESSAGE_ID_ERROR: &str =
    "An earlier send with this message id was rejected; retry it under a new message id";

/// Protocol features are advertised explicitly because personal/integration
/// builds may share a semver with upstream while exposing a different RPC and
/// document surface.
pub mod capabilities {
    pub const MESSAGE_QUEUE_V1: &str = "message-queue-v1";
    pub const MESSAGE_QUEUE_ACTIONS_V1: &str = "message-queue-actions-v1";
    pub const MESSAGE_QUEUE_ATTACHMENTS_V1: &str = "message-queue-attachments-v1";
    pub const MESSAGE_QUEUE_CLEAN_ATTACHMENT_TEXT_V1: &str =
        "message-queue-clean-attachment-text-v1";
    pub const MESSAGE_QUEUE_EDIT_LEASE_V1: &str = "message-queue-edit-lease-v1";
    /// The host selects delivery for durable automatic-message commands.
    pub const AUTO_MESSAGE_V1: &str = "auto-message-v1";
    /// The host opens a follow-up chat for a reply to a finished scheduled
    /// run (`createChat` with `followupOf`, `setScheduledFollowupsInPlace`).
    /// Without it a reply continues in the run's own chat.
    pub const SCHEDULED_FOLLOWUP_CHAT_V1: &str = "scheduled-followup-chat-v1";
    /// Work Outline rows are readable and writable on this host (registry
    /// rows, `WatchWorkOutline`, `WorkOutlineMutate`).
    pub const WORK_OUTLINE_V1: &str = "work-outline-v1";
    /// The host can create and persist project documentation inventories.
    pub const PROJECT_DOCUMENT_INVENTORY_V1: &str = "project-document-inventory-v1";
    /// The host runs documentation re-sync jobs (`ProjectResync`).
    pub const PROJECT_RESYNC_V1: &str = "project-resync-v1";
    /// The host understands instruction-bearing commands (`runWithInstructions`)
    /// and queued-row pins, resolves, verifies, and delivers Work Outline
    /// instruction envelopes (version 1), and rejects rather than omits them.
    /// Hosts also stamp one [`work_outline_instruction_envelope_for`] token per
    /// harness whose delivery probe passes
    /// ([`current_with_instruction_harnesses`]).
    pub const WORK_OUTLINE_INSTRUCTION_ENVELOPE_V1: &str = "work-outline-instruction-envelope-v1";
    /// The host stores, resolves, and validates multi-repository execution
    /// configurations (`configureExecution`, `ValidateExecutionConfiguration`,
    /// `DescribeExecutionRepository`). Clients forward validation only to
    /// owners that advertise it.
    pub const WORK_OUTLINE_MULTI_REPO_V1: &str = "work-outline-multi-repo-v1";
    /// The host runs the idempotent Work Outline launch workflow
    /// (`CreateChatForWorkItem`, `ContinueChatForWorkItem`) and enforces the
    /// captured execution binding at every dispatch. Clients forward a launch
    /// only to owners that advertise it.
    pub const WORK_OUTLINE_LAUNCH_V1: &str = "work-outline-launch-v1";
    /// The host honors `standingRole` on `CreateChatForWorkItem` (adopts the
    /// new Chat as a project's Manager) and carries standing roles in the
    /// Work Outline snapshot. Clients start a Manager only on owners that
    /// advertise it: older hosts would drop the field and make a plain Chat.
    pub const STANDING_ROLE_LAUNCH_V1: &str = "standing-role-launch-v1";
    /// The host runs `StartPrReview` (check out a PR like the Cofactr
    /// launcher and start a review Chat). Clients forward a PR review start
    /// only to devices that advertise it.
    pub const TOKEN_USAGE_V1:&str="token-usage-v1";
    /// Agent-type filters and efficiency diagnostics on the token-usage RPC.
    pub const TOKEN_USAGE_INSIGHTS_V1: &str = "token-usage-insights-v1";
    pub const PR_REVIEW_LAUNCH_V1: &str = "pr-review-launch-v1";
    /// Review launches honor `mergeGate` and the Space's review launch
    /// defaults, and the Claude Code, Codex and Antigravity harnesses run the
    /// `agent` model option as a named agent definition. Clients offer the
    /// merge-gate toggle and agent defaults, and engines forward a review
    /// that names an agent or a merge gate, only to hosts that advertise it.
    pub const REVIEW_LAUNCH_AGENT_V1: &str = "review-launch-agent-v1";
    /// The host stores a scheduled task's `workItemId`, attaches each run to
    /// that item and delivers its instructions. Clients offer the Work item
    /// field only for hosts that advertise it; older hosts drop the field.
    pub const SCHEDULED_TASK_WORK_ITEM_V1: &str = "scheduled-task-work-item-v1";
    /// The host stores scheduled task output modes and launches background runs.
    pub const SCHEDULED_TASK_OUTPUT_V1: &str = "scheduled-task-output-v1";
    /// The host supports the after-success policy for Background runs.
    pub const SCHEDULED_TASK_AFTER_SUCCESS_V1: &str = "scheduled-task-after-success-v1";
    /// Interactive scheduled runs can continue a standing chat.
    pub const SCHEDULED_TASK_STANDING_CHAT_V1: &str = "scheduled-task-standing-chat-v1";
    /// The host stores a scheduled task's `writeToNotion` setting and passes it
    /// to runs through the prompt and `MAST_SCHEDULED_WRITE_TO_NOTION`.
    pub const SCHEDULED_TASK_NOTION_WRITES_V1: &str = "scheduled-task-notion-writes-v1";
    /// The host serves `briefing_read`, stores the `briefingIndex` setting and
    /// handles the `setBriefingIndex` scheduled-tasks request. Clients offer the
    /// switch only for hosts that advertise it.
    pub const BRIEFING_READ_V1: &str = "briefing-read-v1";
    /// The host previews and applies scheduled-run chat cleanup.
    pub const SCHEDULED_RUN_CLEANUP_V1: &str = "scheduled-run-cleanup-v1";
    /// The host stores the scheduled-run retention setting, handles
    /// `setRetention`, and permanently deletes archived scheduled-run chats
    /// that outlive it, recording `purgedAt` on the run.
    pub const SCHEDULED_RUN_RETENTION_V1: &str = "scheduled-run-retention-v1";
    /// The host serves the Linear RPCs (`LinearStatus` …) and understands the
    /// Linear Work Outline operations (`setSpaceLinearEnabled`,
    /// `createWorkItemFromLinear`, `linkLinearProject`).
    pub const LINEAR_V1: &str = crate::linear::LINEAR_CAPABILITY_V1;
    /// The host runs the PR review sync for its Spaces, serves the `PR_*`
    /// RPCs (`PrStatus`, `PrReviewSyncNow`, `PrMyOpen`, `PrReviewRequested`),
    /// and understands `setPrReviewSyncDestination` and system-origin
    /// Required Actions.
    pub const PR_REVIEW_SYNC_V1: &str = crate::pr_review_sync::PR_REVIEW_SYNC_CAPABILITY_V1;
    /// The host stores planning artifacts for its Spaces, serves the
    /// artifact RPCs (`WatchArtifacts`, `ArtifactContent`, `ArtifactRegister`,
    /// `ArtifactPromote`, `ArtifactPin`, render-check routing), and gives
    /// agents the `artifact_*` tools.
    pub const ARTIFACTS_V1: &str = crate::artifacts::ARTIFACTS_CAPABILITY_V1;
    /// The host creates side chats (`createChat` with `sideOf`), forks or
    /// seeds their first run from the main chat, and serves
    /// `AbsorbSideChat`.
    pub const SIDE_CHAT_V1: &str = "side-chat-v1";
    /// The host reads and writes the per-user user-config rows
    /// (`userInstructions`, `userSkills`, `userSkillFiles`, `userHooks`).
    /// A peer without it ignores those kinds and never deletes them.
    pub const USER_CONFIG_V1: &str = crate::user_config::USER_CONFIG_CAPABILITY_V1;
    /// The host supports solo chat handoff and automatic work-item ownership.
    pub const CHAT_HANDOFF_V1: &str = "chat-handoff-v1";
    /// The host applies the user's archive choice and transfers chat pins and roles.
    pub const CHAT_HANDOFF_PREFERENCES_V1: &str = "chat-handoff-preferences-v1";
    /// The host moves a standing role (manager or assistant) to the
    /// successor when one of its role chats hands off. Without it a hand-off
    /// of a role chat would start the successor and move workers but leave
    /// the role on the predecessor, so callers refuse to route one there.
    pub const STANDING_ROLE_HANDOFF_V1: &str = "standing-role-handoff-v1";
    /// The host enforces the project-scoped manager grant: the chat holding a
    /// manager role reaches the chats and outline of its project. A host
    /// without it never grants that reach, so a manager placed there would
    /// be refused its own project's chats.
    pub const PROJECT_MANAGER_GRANT_V1: &str = "project-manager-grant-v1";
    /// The host gives a project's Manager its role instructions and holds
    /// every run of it read-only. A Manager is started or handed off only on
    /// hosts that advertise it: an older host would run it with neither.
    pub const MANAGER_ROLE_V1: &str = "manager-role-v1";
    /// `QueueMessage` with a caller-chosen `messageId` is idempotent across the
    /// whole send: it replays a row still held, already drained into the
    /// transcript, or sent as a command, follows a Manager hand-off chain, and
    /// refuses an id whose command the host rejected. A host without it may
    /// queue the text again, so a caller that replays a delivery by
    /// re-sending (rather than sending for the first time) refuses to.
    pub const MESSAGE_QUEUE_ID_REPLAY_V1: &str = "message-queue-id-replay-v1";
    /// Replies addressed only to the original live question resolver.
    pub const RESPOND_SCOPED_LIVE_INPUT_V1: &str = "respond-scoped-live-input-v1";
    /// The host runs the Lead tier: a Lead started there (a work-item launch,
    /// or a chat a paired Manager made with a `leadItemId`) is read-only,
    /// counts against the Lead and Worker limits, and reports to its Manager
    /// as a bounded digest. An older host would run it as a plain chat whose
    /// whole report reaches the Manager, so a Lead is only placed on a host
    /// that advertises it.
    pub const LEAD_TIER_V1: &str = "lead-tier-v1";
    /// The host runs item Coordinators and depth-3 item roles (a Lead under a
    /// Lead). An older host would run a Coordinator as a plain chat.
    pub const COORDINATOR_ROLE_V1: &str = "coordinator-role-v1";
    /// The host runs item Reviewers and Verifiers: leaf roles that check an
    /// item, report to its nearest live Manager, Lead or Coordinator and
    /// never set its status. An older host would reject the role kind.
    pub const REVIEW_ROLES_V1: &str = "review-roles-v1";
    /// The host adopts an existing chat into a project's vacant Manager slot
    /// (`AdoptManagerChat`).
    pub const MANAGER_ADOPT_V1: &str = "manager-adopt-v1";
    /// `AdoptManagerChat` reads `role` and fills an item's Lead or
    /// Coordinator slot. An older host ignores `role` and would treat the
    /// call as a Manager adoption, so callers send `role` only to hosts
    /// that advertise this.
    pub const ITEM_ROLE_ADOPT_V1: &str = "item-role-adopt-v1";
    /// The host reparents a chat (`ReparentChat`).
    pub const CHAT_REPARENT_V1: &str = "chat-reparent-v1";
    /// The host stores and applies per-role model defaults
    /// (`SetRoleModelDefault`, `roleModelDefaults`, item `modelDefaults`).
    /// Clients send the mutation only to hosts that advertise it: an older
    /// host would drop it.
    pub const ROLE_MODEL_DEFAULTS_V1: &str = "role-model-defaults-v1";
    /// The host reads and writes the directive ledger (`directives`,
    /// `directiveCopies`, `directiveSetRevisions`; the directive
    /// `WorkOutlineMutate` ops and the `*Directive*` RPCs).
    pub const DIRECTIVE_LEDGER_V1: &str = "directive-ledger-v1";
    /// The host writes and resolves ledger-v2 directives: kinds `focus`,
    /// `task` and `override`, unapproved rows in force at low weight, the
    /// `renew` and `seen` review actions, and lapses stored as `expiresWhen`.
    /// Clients offer the new kinds only to hosts that advertise it.
    pub const DIRECTIVE_LEDGER_V2: &str = "directive-ledger-v2";
    /// The host resolves a configurable directive lifetime (T15): the
    /// `directiveLifetimeMs` setting on work items, Space settings and the
    /// global `preferences` row, the `setDirectiveLifetime` and
    /// `reconcileDirectiveLapses` ops, and the `lapseBasis` directive field.
    /// Clients send the setting only to hosts that advertise it.
    pub const DIRECTIVE_LIFETIME_V1: &str = "directive-lifetime-v1";
    /// The host routes directives into sub-project sets (T16): `routedBy`,
    /// `routingReason` and `routeProposal` directive fields, the
    /// `proposeDirectiveRoute` op and the `move` / `keepHere` review actions.
    /// Clients send them only to hosts that advertise it.
    pub const DIRECTIVE_ROUTING_V1: &str = "directive-routing-v1";
    /// A paired-device listener answers `PeerKeyedCall`, `PeerCallOutcome` and
    /// `PeerCallAck` and serves only reads to a connection that is not the
    /// engine's own link. Agent writes go only to a peer that advertises it.
    pub const PEER_KEYED_CALL_V1: &str = "peer-keyed-call-v1";
    /// The host retires directive copies (the `retireDirectiveCopy` and
    /// `dismissDirectiveCopy` ops, the copy `retirement` value, and the
    /// `DismissDirectiveCopy`, `DismissOwedUpdate` and `ImportDirectives`
    /// RPCs). Peers without it show "peer cannot retire".
    pub const DIRECTIVE_RETIRE_V1: &str = "directive-retire-v1";
    /// The host reads and writes Daily Briefing rows (`briefingSettings`,
    /// `briefingBinding`, `briefingFeed`, `briefingEdition`; see
    /// [`crate::briefing`]). Peers without it are listed in a task's Briefing
    /// field as "needs update". Not in [`CURRENT`] until the writer and
    /// assembler land: advertising it earlier would promise rows nobody writes.
    pub const BRIEFING_V1: &str = "briefing-v1";

    /// Whether this build writes Daily Briefing rows at all: only once
    /// [`BRIEFING_V1`] is advertised in [`CURRENT`], so a build that lands
    /// before the edge is verified syncs no briefing rows.
    pub fn briefing_enabled() -> bool {
        CURRENT.contains(&BRIEFING_V1)
    }

    /// The host knows the Space Manager role (`spaceManager` role rows,
    /// `SetSpaceManagerEnabled`, `StartSpaceManager`,
    /// `SetSpaceManagerBulkConfirmation`). A Space Manager launch is never
    /// forwarded to an owner without it: an older owner skips the role row,
    /// so the role stays inert there.
    pub const SPACE_MANAGER_V1: &str = "space-manager-v1";

    /// Per-harness token: `work-outline-instruction-envelope-v1/<harness>`,
    /// where `<harness>` is the harness id's wire spelling (`claude-code`,
    /// `codex`, ...).
    pub fn work_outline_instruction_envelope_for(harness: crate::HarnessId) -> String {
        let name = serde_json::to_value(harness)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        format!("{WORK_OUTLINE_INSTRUCTION_ENVELOPE_V1}/{name}")
    }

    pub const CURRENT: &[&str] = &[
        MESSAGE_QUEUE_V1,
        MESSAGE_QUEUE_ACTIONS_V1,
        MESSAGE_QUEUE_ATTACHMENTS_V1,
        MESSAGE_QUEUE_CLEAN_ATTACHMENT_TEXT_V1,
        MESSAGE_QUEUE_EDIT_LEASE_V1,
        AUTO_MESSAGE_V1,
        SCHEDULED_FOLLOWUP_CHAT_V1,
        WORK_OUTLINE_V1,
        PROJECT_DOCUMENT_INVENTORY_V1,
        PROJECT_RESYNC_V1,
        WORK_OUTLINE_INSTRUCTION_ENVELOPE_V1,
        WORK_OUTLINE_MULTI_REPO_V1,
        WORK_OUTLINE_LAUNCH_V1,
        STANDING_ROLE_LAUNCH_V1,
        PR_REVIEW_LAUNCH_V1,
        REVIEW_LAUNCH_AGENT_V1,
        SCHEDULED_TASK_WORK_ITEM_V1,
        SCHEDULED_TASK_OUTPUT_V1,
        SCHEDULED_TASK_AFTER_SUCCESS_V1,
        SCHEDULED_TASK_STANDING_CHAT_V1,
        SCHEDULED_TASK_NOTION_WRITES_V1,
        BRIEFING_READ_V1,
        SCHEDULED_RUN_CLEANUP_V1,
        SCHEDULED_RUN_RETENTION_V1,
        TOKEN_USAGE_V1,
        TOKEN_USAGE_INSIGHTS_V1,
        LINEAR_V1,
        PR_REVIEW_SYNC_V1,
        ARTIFACTS_V1,
        SIDE_CHAT_V1,
        CHAT_HANDOFF_V1,
        CHAT_HANDOFF_PREFERENCES_V1,
        STANDING_ROLE_HANDOFF_V1,
        PROJECT_MANAGER_GRANT_V1,
        MANAGER_ROLE_V1,
        MESSAGE_QUEUE_ID_REPLAY_V1,
        RESPOND_SCOPED_LIVE_INPUT_V1,
        LEAD_TIER_V1,
        COORDINATOR_ROLE_V1,
        REVIEW_ROLES_V1,
        MANAGER_ADOPT_V1,
        ITEM_ROLE_ADOPT_V1,
        CHAT_REPARENT_V1,
        ROLE_MODEL_DEFAULTS_V1,
        DIRECTIVE_LEDGER_V1,
        PEER_KEYED_CALL_V1,
        DIRECTIVE_RETIRE_V1,
        USER_CONFIG_V1,
        DIRECTIVE_LEDGER_V2,
        SPACE_MANAGER_V1,
        DIRECTIVE_LIFETIME_V1,
        DIRECTIVE_ROUTING_V1,
    ];

    pub fn current() -> Vec<String> {
        CURRENT.iter().map(|value| (*value).to_string()).collect()
    }

    /// [`current`] plus the per-harness instruction tokens for `harnesses`
    /// (those whose delivery probe passed on this host).
    pub fn current_with_instruction_harnesses(harnesses: &[crate::HarnessId]) -> Vec<String> {
        let mut all = current();
        for harness in harnesses {
            let token = work_outline_instruction_envelope_for(*harness);
            if !all.contains(&token) {
                all.push(token);
            }
        }
        all
    }

    /// Whether `token` is a per-harness instruction token.
    pub fn is_instruction_harness_token(token: &str) -> bool {
        token
            .strip_prefix(WORK_OUTLINE_INSTRUCTION_ENVELOPE_V1)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    }

    /// [`current`] plus the per-harness instruction tokens a previous stamp
    /// advertised: boot re-registration keeps them until the probes restamp,
    /// so a restart never briefly reports "no harness can deliver".
    pub fn current_preserving_instruction_harnesses(previous: &[String]) -> Vec<String> {
        let mut all = current();
        for token in previous {
            if is_instruction_harness_token(token) && !all.contains(token) {
                all.push(token.clone());
            }
        }
        all
    }
}

/// The fixed data boundary selected when an engine runtime is assembled.
///
/// Authentication can change while a runtime is alive, but its workspace scope
/// cannot. Switching scopes requires assembling a new runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceScope {
    Local,
    Synced,
    Development,
}

/// Stable information about the engine runtime reached by a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineInfo {
    pub device_id: String,
    pub workspace_scope: WorkspaceScope,
    /// SDK selected by the owning engine, absent on older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_sdk_version: Option<String>,
    /// Supported protocol/document features. Missing on older engines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl EngineInfo {
    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|value| value == capability)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_scope_uses_wire_safe_names() {
        for (scope, encoded) in [
            (WorkspaceScope::Local, "\"local\""),
            (WorkspaceScope::Synced, "\"synced\""),
            (WorkspaceScope::Development, "\"development\""),
        ] {
            assert_eq!(serde_json::to_string(&scope).unwrap(), encoded);
            assert_eq!(
                serde_json::from_str::<WorkspaceScope>(encoded).unwrap(),
                scope
            );
        }
    }

    #[test]
    fn engine_info_uses_camel_case_fields() {
        let info = EngineInfo {
            device_id: "device-1".into(),
            workspace_scope: WorkspaceScope::Local,
            cursor_sdk_version: Some("1.0.31".into()),
            capabilities: capabilities::current(),
        };
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            serde_json::json!({
                "deviceId": "device-1",
                "workspaceScope": "local",
                "cursorSdkVersion": "1.0.31",
                "capabilities": [
                    "message-queue-v1",
                    "message-queue-actions-v1",
                    "message-queue-attachments-v1",
                    "message-queue-clean-attachment-text-v1",
                    "message-queue-edit-lease-v1",
                    "auto-message-v1",
                    "scheduled-followup-chat-v1",
                    "work-outline-v1",
                    "project-document-inventory-v1",
                    "project-resync-v1",
                    "work-outline-instruction-envelope-v1",
                    "work-outline-multi-repo-v1",
                    "work-outline-launch-v1",
                    "standing-role-launch-v1",
                    "pr-review-launch-v1",
                    "review-launch-agent-v1",
                    "scheduled-task-work-item-v1",
                    "scheduled-task-output-v1",
                    "scheduled-task-after-success-v1",
                    "scheduled-task-standing-chat-v1",
                    "scheduled-task-notion-writes-v1",
                    "briefing-read-v1",
                    "scheduled-run-cleanup-v1",
                    "scheduled-run-retention-v1",
                    "token-usage-v1",
                    "token-usage-insights-v1",
                    "linear-v1",
                    "pr-review-sync-v1",
                    "artifacts-v1",
                    "side-chat-v1",
                    "chat-handoff-v1",
                    "chat-handoff-preferences-v1",
                    "standing-role-handoff-v1",
                    "project-manager-grant-v1",
                    "manager-role-v1",
                    "message-queue-id-replay-v1",
                    "respond-scoped-live-input-v1",
                    "lead-tier-v1",
                    "coordinator-role-v1",
                    "review-roles-v1",
                    "manager-adopt-v1",
                    "item-role-adopt-v1",
                    "chat-reparent-v1",
                    "role-model-defaults-v1",
                    "directive-ledger-v1",
                    "peer-keyed-call-v1",
                    "directive-retire-v1",
                    "user-config-v1",
                    "directive-ledger-v2",
                    "space-manager-v1",
                    "directive-lifetime-v1",
                    "directive-routing-v1"
                ],
            })
        );
    }

    #[test]
    fn boot_keeps_previously_stamped_instruction_harness_tokens() {
        let previous = vec![
            "work-outline-instruction-envelope-v1/codex".to_string(),
            "work-outline-instruction-envelope-v1".to_string(),
            "work-outline-instruction-envelope-v1/".to_string(),
            "retired-capability".to_string(),
        ];
        let stamped = capabilities::current_preserving_instruction_harnesses(&previous);
        let mut expected = capabilities::current();
        expected.push("work-outline-instruction-envelope-v1/codex".into());
        assert_eq!(stamped, expected);
        assert_eq!(
            capabilities::current_preserving_instruction_harnesses(&[]),
            capabilities::current()
        );
    }

    #[test]
    fn instruction_envelope_capability_tokens_are_pinned() {
        assert_eq!(
            capabilities::WORK_OUTLINE_INSTRUCTION_ENVELOPE_V1,
            "work-outline-instruction-envelope-v1"
        );
        assert_eq!(
            capabilities::work_outline_instruction_envelope_for(crate::HarnessId::ClaudeCode),
            "work-outline-instruction-envelope-v1/claude-code"
        );
        assert_eq!(
            capabilities::work_outline_instruction_envelope_for(crate::HarnessId::Codex),
            "work-outline-instruction-envelope-v1/codex"
        );
        // Delivery shipped: the engine token is static; harness tokens are
        // added per probe.
        assert!(
            capabilities::CURRENT.contains(&capabilities::WORK_OUTLINE_INSTRUCTION_ENVELOPE_V1)
        );
        let probed = capabilities::current_with_instruction_harnesses(&[
            crate::HarnessId::ClaudeCode,
            crate::HarnessId::ClaudeCode,
        ]);
        assert_eq!(
            probed
                .iter()
                .filter(|t| t.as_str() == "work-outline-instruction-envelope-v1/claude-code")
                .count(),
            1
        );
        assert!(!probed.iter().any(|t| t.ends_with("/codex")));
    }

    #[test]
    fn old_engine_info_defaults_to_no_capabilities() {
        let info: EngineInfo = serde_json::from_value(serde_json::json!({
            "deviceId": "old",
            "workspaceScope": "synced"
        }))
        .unwrap();
        assert!(info.capabilities.is_empty());
        assert!(info.cursor_sdk_version.is_none());
        assert!(!info.supports(capabilities::MESSAGE_QUEUE_V1));
    }
}
