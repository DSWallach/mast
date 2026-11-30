//! Worker-event wakes for orchestrator chats: wire types.
//!
//! An orchestrator (a chat that started worker chats) is told about what its
//! workers do through one batched, system-attributed message instead of
//! waiting for the user to ask "status?". The engine owns the batching and
//! the user-first rules; these are the settings and the read model the UI
//! renders (Team tab header, Item tab, "N updates held" chip, unseen marks).

use serde::{Deserialize, Serialize};

/// What happened to a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WakeEventKind {
    /// A Required Action was raised (including "Ready to merge").
    ActionRaised,
    /// A Required Action was resolved.
    ActionResolved,
    /// The worker's run errored.
    Errored,
    /// The worker finished a turn.
    TurnFinished,
    /// A PR was opened (linked) for the worker.
    PrOpened,
    /// A PR was merged for the worker.
    PrMerged,
    /// The worker sent a report to its parent chat (`report_to_parent`).
    WorkerReport,
    /// A worker is waiting for the user to answer a prompt.
    AwaitingInput,
    /// A completed worker turn had failed Mast tool calls.
    ToolCallsFailed,
    /// A worker exhausted its automatic continuation attempts.
    AutoContinueStopped,
    /// A queued item of the Manager's project is ready to start (project work
    /// queue). It follows the chat's master wake switch only: no per-kind
    /// setting, because queuing is the user's explicit request.
    QueueReady,
    /// One tool call of a working worker has run a long time with no output
    /// (a hung wait or command). Follows the chat's master wake switch only,
    /// like `QueueReady`: it says a worker may be stuck even though it shows
    /// as working.
    LongToolCall,
    /// An external run changed in a way that needs the orchestrator: it
    /// finished, failed, was orphaned, stayed unknown, or the box capacity
    /// was reached. Follows the chat's master wake switch only, like
    /// `QueueReady`.
    ExternalRunChanged,
    /// An autonomous child worker (a child chat whose work item's task spec
    /// sets `requiredReport`) is waiting on an approval. Delivered without
    /// the batch window or the recent-activity hold; follows the
    /// `awaitingInput` setting. Interactive chats never raise it.
    WorkerAwaitingApproval,
    /// An autonomous child worker shows as working but has streamed nothing
    /// for a while with no tool call, command or child chat running, or hit
    /// the same tool error three times in a row. Notify-only: nothing is
    /// stopped. Follows the chat's master wake switch only.
    WorkerStalled,
}

impl WakeEventKind {
    pub const ALL: [WakeEventKind; 15] = [
        Self::ActionRaised,
        Self::ActionResolved,
        Self::Errored,
        Self::TurnFinished,
        Self::PrOpened,
        Self::PrMerged,
        Self::WorkerReport,
        Self::AwaitingInput,
        Self::ToolCallsFailed,
        Self::AutoContinueStopped,
        Self::QueueReady,
        Self::LongToolCall,
        Self::ExternalRunChanged,
        Self::WorkerAwaitingApproval,
        Self::WorkerStalled,
    ];
}

/// Per-orchestrator-chat wake settings. Required Actions (raised and
/// resolved), errors, turn-finished events, worker reports, awaiting input and
/// tool failures are on by default; PR events are off by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WakeSettings {
    /// Master switch for this chat.
    pub enabled: bool,
    /// Required Actions raised / resolved.
    pub required_actions: bool,
    /// A worker errored.
    pub errors: bool,
    /// A worker finished a turn. Never wakes on its own: it is listed in
    /// the next batch that has something to act on.
    pub turn_finished: bool,
    /// A PR was opened / merged for a worker.
    pub prs: bool,
    /// A worker sent a report to this chat (`report_to_parent`).
    pub worker_reports: bool,
    /// A worker is waiting for a question or approval.
    pub awaiting_input: bool,
    /// Failed Mast agent-tool calls in a worker turn.
    pub tool_calls_failed: bool,
    /// Continue eligible workers whose work item remains open.
    pub auto_continue: bool,
}

impl Default for WakeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            required_actions: true,
            errors: true,
            turn_finished: true,
            prs: false,
            worker_reports: true,
            awaiting_input: true,
            tool_calls_failed: true,
            auto_continue: false,
        }
    }
}

impl WakeSettings {
    /// Whether an event of `kind` should wake the orchestrator.
    pub fn wakes_for(&self, kind: WakeEventKind) -> bool {
        self.enabled
            && match kind {
                WakeEventKind::ActionRaised | WakeEventKind::ActionResolved => {
                    self.required_actions
                }
                WakeEventKind::Errored => self.errors,
                WakeEventKind::TurnFinished => self.turn_finished,
                WakeEventKind::PrOpened | WakeEventKind::PrMerged => self.prs,
                WakeEventKind::WorkerReport => self.worker_reports,
                WakeEventKind::AwaitingInput | WakeEventKind::WorkerAwaitingApproval => {
                    self.awaiting_input
                }
                WakeEventKind::ToolCallsFailed => self.tool_calls_failed,
                WakeEventKind::AutoContinueStopped => self.auto_continue,
                WakeEventKind::QueueReady
                | WakeEventKind::LongToolCall
                | WakeEventKind::ExternalRunChanged
                | WakeEventKind::WorkerStalled => true,
            }
    }
}

/// Why held events are not being delivered right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub enum WakeHoldReason {
    /// Collecting the batch window.
    #[default]
    Window,
    /// The orchestrator is mid-turn (or waiting on a question).
    Busy,
    /// The user has messages queued in this chat.
    Queued,
    /// The user has a non-empty composer draft in this chat.
    Draft,
    /// The user interacted with this chat recently.
    RecentActivity,
    /// Only routine events are held (finished turns, stopped auto-continues).
    /// They ride the next batch that has something to act on.
    Routine,
}

/// One worker event as shown to the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeEventView {
    pub id: String,
    pub worker_chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_title: Option<String>,
    pub kind: WakeEventKind,
    /// One-line text, exactly what the orchestrator is told.
    pub summary: String,
    /// The worker's full report text (`WorkerReport` events only; capped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    pub at_ms: i64,
    /// Told to the orchestrator already.
    pub delivered: bool,
    /// Happened after the orchestrator's last turn started, so the
    /// orchestrator may not have seen it.
    pub unseen: bool,
}

/// Read model for one chat: its settings, what is held, what it has not seen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WakeStatus {
    pub chat_id: String,
    /// The chat has workers (child chats or chats under its project's
    /// worker destination), so wakes apply to it.
    pub is_orchestrator: bool,
    #[serde(default)]
    pub settings: WakeSettings,
    /// Events waiting for delivery.
    #[serde(default)]
    pub held: Vec<WakeEventView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_reason: Option<WakeHoldReason>,
    /// When the earliest time-based hold ends (epoch ms), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_delivery_at_ms: Option<i64>,
    /// Recent events (held or delivered) newest first, `unseen` marked.
    #[serde(default)]
    pub recent: Vec<WakeEventView>,
    /// Count of `recent` events with `unseen`.
    #[serde(default)]
    pub unseen_count: u32,
}

/// `SetWakeSettings` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWakeSettingsParams {
    pub chat_id: String,
    pub settings: WakeSettings,
}

/// `NoteChatUserActivity` params: the user is acting in this chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteChatUserActivityParams {
    pub chat_id: String,
    /// The composer draft is non-empty (`None` = unchanged). Held events stay
    /// held while this is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_non_empty: Option<bool>,
}

/// Longest report text a parent is sent; longer ones are cut and marked.
pub const MAX_WORKER_REPORT_BYTES: usize = 4096;

/// `ReportToParent` params: `chat_id` is the reporting worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportToParentParams {
    pub chat_id: String,
    pub text: String,
    /// The tested commit and evidence. The engine starts one reviewer for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<crate::ReportCompletion>,
}

/// `ReportToParent` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportToParentResult {
    pub parent_chat_id: String,
    /// `queuedForParent`, or `parentReportsOff` when the parent turned
    /// worker reports off (nothing was queued).
    pub delivery: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_reason: Option<WakeHoldReason>,
    /// When a time-based hold ends (epoch ms): the report goes out then if
    /// the parent is idle. Absent while the parent is busy or has queued
    /// messages (it goes out after that turn or queue).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_delivery_at_ms: Option<i64>,
    pub truncated: bool,
}

/// Cut `text` to [`MAX_WORKER_REPORT_BYTES`] on a char boundary, marking a
/// cut. Returns the text and whether it was cut.
pub fn cap_worker_report(text: &str) -> (String, bool) {
    let text = text.trim();
    if text.len() <= MAX_WORKER_REPORT_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_WORKER_REPORT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (
        format!(
            "{}\n[truncated: first {end} of {} bytes; the rest is in the worker's transcript, read_chat]",
            &text[..end],
            text.len()
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_enable_worker_blocker_wakes_and_allow_disabling_each() {
        let mut settings: WakeSettings =
            serde_json::from_str(r#"{"enabled":true,"errors":false}"#).unwrap();
        assert!(!settings.auto_continue);
        assert!(settings.wakes_for(WakeEventKind::AwaitingInput));
        assert!(settings.wakes_for(WakeEventKind::ToolCallsFailed));
        settings.awaiting_input = false;
        assert!(!settings.wakes_for(WakeEventKind::AwaitingInput));
        assert!(settings.wakes_for(WakeEventKind::ToolCallsFailed));
        settings.tool_calls_failed = false;
        assert!(!settings.wakes_for(WakeEventKind::ToolCallsFailed));
        let encoded = serde_json::to_value(settings).unwrap();
        assert_eq!(encoded["awaitingInput"], false);
        assert_eq!(encoded["toolCallsFailed"], false);
        assert_eq!(encoded["autoContinue"], false);
    }

    #[test]
    fn autonomous_worker_kinds_follow_awaiting_input_and_the_master_switch() {
        let mut settings = WakeSettings::default();
        assert!(settings.wakes_for(WakeEventKind::WorkerAwaitingApproval));
        assert!(settings.wakes_for(WakeEventKind::WorkerStalled));
        settings.awaiting_input = false;
        assert!(!settings.wakes_for(WakeEventKind::WorkerAwaitingApproval));
        assert!(settings.wakes_for(WakeEventKind::WorkerStalled));
        settings.enabled = false;
        assert!(!settings.wakes_for(WakeEventKind::WorkerStalled));
        assert_eq!(
            serde_json::to_value(WakeEventKind::WorkerAwaitingApproval).unwrap(),
            "workerAwaitingApproval"
        );
        assert_eq!(serde_json::to_value(WakeEventKind::WorkerStalled).unwrap(), "workerStalled");
    }
}
