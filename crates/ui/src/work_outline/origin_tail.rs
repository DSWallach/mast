//! The origin column's multi-turn tail (R13): the last few turns of the
//! selected request's origin chat. The chat's doc is watched through the
//! same `WatchDocMessages` feed a side chat uses (`watch_subagent_doc`), held
//! while that request is selected and released when the selection moves or
//! the list goes away. Turns are cached per request, so switching back shows
//! them at once, and they do not depend on the chat open in the main pane.

use std::collections::HashMap;

use gpui::{App, Entity};
use mast_doc::{MessagePart, MessageRole, SessionMessageEntry};

use crate::state::AppState;

/// How many turns the card shows.
pub(crate) const ORIGIN_TAIL_TURNS: usize = 3;

/// Turn text kept per turn, in chars. The card clamps to a few lines, so the
/// cache never needs a long message whole.
pub(crate) const ORIGIN_TURN_MAX_CHARS: usize = 600;

/// One turn on the card: who spoke and the visible text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TailTurn {
    pub from_user: bool,
    pub text: String,
}

/// The last `n` user or assistant turns with visible text, oldest first.
/// Tool calls, reasoning and system notes are left out.
pub(crate) fn tail_turns(entries: &[SessionMessageEntry], n: usize) -> Vec<TailTurn> {
    let mut turns: Vec<TailTurn> = entries
        .iter()
        .rev()
        .filter(|entry| matches!(entry.role, MessageRole::User | MessageRole::Assistant))
        .filter_map(|entry| {
            let text = entry
                .parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text, .. } => Some(text.trim()),
                    _ => None,
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let text = if entry.role == MessageRole::User {
                crate::attachments::user_message_rail_text(&text)
            } else {
                text
            };
            (!text.trim().is_empty()).then(|| TailTurn {
                from_user: entry.role == MessageRole::User,
                text: clip(text),
            })
        })
        .take(n)
        .collect();
    turns.reverse();
    turns
}

fn clip(text: String) -> String {
    match text.char_indices().nth(ORIGIN_TURN_MAX_CHARS) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text,
    }
}

/// The watch the origin column holds, and the turns it has seen per request.
#[derive(Default)]
pub(crate) struct OriginTail {
    /// The chat whose doc is held, and the request it is held for.
    held: Option<(String, String)>,
    cache: HashMap<String, Vec<TailTurn>>,
}

impl OriginTail {
    /// Hold `chat_id`'s doc for `request_id` (releasing any other), and
    /// return the request's turns: fresh ones once the watch has replayed,
    /// else what was cached for it.
    pub(crate) fn turns(
        &mut self,
        state: &Entity<AppState>,
        request_id: &str,
        chat_id: &str,
        cx: &mut App,
    ) -> Vec<TailTurn> {
        if self.held.as_ref().map(|(chat, _)| chat.as_str()) != Some(chat_id) {
            self.release(state, cx);
            let chat = chat_id.to_owned();
            let state = state.clone();
            // The watch spawns a task on the state; run it after this frame.
            cx.defer(move |cx| {
                state.update(cx, |state, cx| {
                    state.acquire_subagent_doc(&chat);
                    state.watch_subagent_doc(chat, cx);
                })
            });
        }
        self.held = Some((chat_id.to_owned(), request_id.to_owned()));
        let fresh = tail_turns(state.read(cx).sub_transcript(chat_id), ORIGIN_TAIL_TURNS);
        if fresh.is_empty() {
            return self.cache.get(request_id).cloned().unwrap_or_default();
        }
        self.cache.insert(request_id.to_owned(), fresh.clone());
        fresh
    }

    /// Drop the held watch (selection gone, column hidden, list released).
    pub(crate) fn release(&mut self, state: &Entity<AppState>, cx: &mut App) {
        if let Some((chat, _)) = self.held.take() {
            let state = state.clone();
            cx.defer(move |cx| state.update(cx, |state, _| state.unwatch_subagent_doc(&chat)));
        }
    }

    /// Forget cached turns for requests no longer open.
    pub(crate) fn retain(&mut self, open: impl Fn(&str) -> bool) {
        self.cache.retain(|request, _| open(request));
    }

    /// Tests: the chat whose doc is held.
    #[cfg(test)]
    pub(crate) fn held_chat(&self) -> Option<&str> {
        self.held.as_ref().map(|(chat, _)| chat.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, role: MessageRole, text: &str) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![MessagePart::Text {
                id: format!("{id}-t"),
                text: text.into(),
            }],
            created_at: 0,
            device_id: "d".into(),
            status: None,
            continuation_of: None,
        }
    }

    #[test]
    fn the_tail_keeps_the_last_turns_with_text_in_order() {
        let entries = vec![
            entry("1", MessageRole::User, "first"),
            entry("2", MessageRole::Assistant, "second"),
            entry("3", MessageRole::System, "note"),
            entry("4", MessageRole::User, "third"),
            entry("5", MessageRole::Assistant, "   "),
            entry("6", MessageRole::Assistant, "fourth"),
        ];
        let turns = tail_turns(&entries, 3);
        let texts: Vec<_> = turns.iter().map(|turn| turn.text.as_str()).collect();
        assert_eq!(texts, ["second", "third", "fourth"]);
        assert_eq!(
            turns.iter().map(|turn| turn.from_user).collect::<Vec<_>>(),
            [false, true, false]
        );
        assert!(tail_turns(&[], 3).is_empty());

        let long = "é".repeat(ORIGIN_TURN_MAX_CHARS + 50);
        let clipped = &tail_turns(&[entry("7", MessageRole::Assistant, &long)], 3)[0].text;
        assert_eq!(clipped.chars().count(), ORIGIN_TURN_MAX_CHARS + 1);
        assert!(clipped.ends_with('…'));
    }
}
