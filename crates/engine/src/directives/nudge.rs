//! The marker-word nudge (IS-T2, design §5.1). At the end of a coordinating
//! chat's completed turn the engine checks David's last message for a short
//! list of marker words. If one matches and the turn proposed no directive, a
//! one-line system message asks the chat to propose it or reply "none". No
//! model runs; each user message is nudged at most once, by a derived id.

use mast_doc::{MessagePart, MessageRole};
use mast_proto::ToolCall;

use super::render::{has_directive_marker, marker_nudge_message_id, marker_nudge_text};
use crate::DocHost;

fn proposes_directive(part: &MessagePart) -> bool {
    match part {
        MessagePart::Tool { call: ToolCall::Mcp { tool, .. }, .. } => tool.ends_with("directive_propose"),
        MessagePart::Tool { call: ToolCall::Unknown { name, .. }, .. } => name.ends_with("directive_propose"),
        _ => false,
    }
}

/// The text of the last message David wrote himself (not a relayed or system
/// message) and whether the chat called `directive_propose` after it.
fn last_human_message(host: &DocHost, chat_id: &str) -> Option<(String, String, bool)> {
    let entries = host.open(chat_id).ok()?.doc().read_entries().ok()?;
    let index = entries.iter().rposition(|entry| {
        matches!(entry.role, MessageRole::User) && {
            let text = entry_text(entry);
            !mast_proto::is_relayed_or_system_message(&text)
                && mast_proto::message_source::classify(&text).0 == mast_proto::message_source::MessageSource::Human
        }
    })?;
    let entry = &entries[index];
    let proposed = entries[index + 1..]
        .iter()
        .any(|later| later.parts.iter().any(proposes_directive));
    Some((entry.id.clone(), entry_text(entry), proposed))
}

fn entry_text(entry: &mast_doc::SessionMessageEntry) -> String {
    entry
        .parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Queue the nudge for `chat_id` when its last human message has a marker
/// word, the turn proposed no directive, and that message was not nudged
/// before. Best effort: a failure is logged and the turn goes on.
pub(crate) fn nudge_if_due(host: &DocHost, chat_id: &str) {
    let Some((message_id, text, proposed)) = last_human_message(host, chat_id) else { return };
    if proposed || !has_directive_marker(&text) {
        return;
    }
    let id = marker_nudge_message_id(chat_id, &message_id);
    // A process remembers what it nudged, so a delivered row that no longer
    // shows in the queue, commands or transcript cannot be nudged twice.
    static NUDGED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let nudged = NUDGED.get_or_init(Default::default);
    if nudged.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&id) {
        return;
    }
    match host.message_id_seen(chat_id, &id) {
        Ok(false) => {}
        Ok(true) => return,
        Err(error) => {
            tracing::warn!(chat = %chat_id, %error, "directive nudge not checked");
            return;
        }
    }
    match host.queue_context_message(chat_id, &id, &marker_nudge_text()) {
        Ok(_) => {
            nudged.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id);
        }
        Err(error) => tracing::warn!(chat = %chat_id, %error, "directive nudge not queued"),
    }
}
