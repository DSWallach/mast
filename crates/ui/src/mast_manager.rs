//! The Mast Manager chat, UI side: which chat it is (the engine owns
//! the designation, `mast_proto::mast_manager`) and the RPC calls.
//! Overview keeps fixed access in its header; Sessions keeps its own section
//! above the space filter and leaves it out of the session lists. Scheduled-task
//! assistants show their task's latest run.

use std::time::{Duration, Instant};

use gpui::Context;
use mast_proto::{Chat, MastManagerDesignation, MastManagerReply};
use mast_rpc::methods;

use crate::state::AppState;

/// Until the first read lands, it is retried this often.
const LOAD_RETRY: Duration = Duration::from_secs(5);

pub(crate) const SET_LABEL: &str = "Make Mast Manager";
pub(crate) const CLEAR_LABEL: &str = "Remove Mast Manager";
/// The Overview slot's kicker and the role's name in the UI.
pub(crate) const ROLE_LABEL: &str = "Mast Manager";
pub(crate) const OFF_LABEL: &str = "Mast Manager is off";
pub(crate) const NO_CHAT_LABEL: &str = "No Mast Manager chat yet";
pub(crate) const START_LABEL: &str = "Start Mast Manager";

/// What the Overview slot shows for the Mast Manager.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MastManagerSlot<'a> {
    /// The first read has not landed: no Start offer yet.
    Loading,
    /// Turned off on this device: a quiet placeholder with a route to Settings.
    Off,
    /// On, but no unarchived chat holds it: offer Start.
    NoChat,
    /// On, held by this chat (a task's latest run).
    On(&'a Chat),
}

/// The amber tag on the slot; none when nothing needs the user.
pub(crate) fn need_you_tag(need_you: usize) -> Option<String> {
    (need_you > 0).then(|| format!("{need_you} need you"))
}

/// The tooltip on the need-you tag: the count covers every Space.
pub(crate) fn need_you_tooltip(need_you: usize) -> String {
    match need_you {
        1 => "1 item needs you, counted across all Spaces".to_string(),
        n => format!("{n} items need you, counted across all Spaces"),
    }
}

/// The Sessions row subtitle: the age of the holder chat's latest message
/// (not necessarily a digest, so it is labelled "Latest"), then the
/// need-you count.
pub(crate) fn digest_subtitle(
    chat: &Chat,
    need_you: usize,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let age = match chat.last_message_at {
        Some(at) => match mast_proto::view::format_time_ago(at, now).as_str() {
            "now" => "Latest · just now".to_string(),
            ago => format!("Latest · {ago} ago"),
        },
        None => "No messages yet".to_string(),
    };
    match need_you_tag(need_you) {
        Some(tag) => format!("{age} · {tag}"),
        None => age,
    }
}

/// The badge on the Mast Manager's row and in session lists.
pub(crate) fn session_badge_label(mast_manager: bool, current: bool) -> Option<&'static str> {
    match (mast_manager, current) {
        (true, true) => Some(CURRENT_BADGE),
        (true, false) => Some("Mast Manager"),
        (false, true) => Some("Current"),
        (false, false) => None,
    }
}

/// The badge on the held chat while it is the open chat.
pub(crate) const CURRENT_BADGE: &str = "Mast Manager · Current";

/// The Overview slot's badge: "Mast Manager · Current" while the held chat
/// is the open chat, none otherwise.
pub(crate) fn slot_badge(slot: MastManagerSlot<'_>, open_chat: Option<&str>) -> Option<&'static str> {
    match slot {
        MastManagerSlot::On(chat) if open_chat == Some(chat.id.as_str()) => {
            session_badge_label(true, true)
        }
        _ => None,
    }
}

#[derive(Debug, Default)]
pub(crate) struct MastManagerState {
    assistant: Option<MastManagerDesignation>,
    /// `None` from an engine that predates the toggle: on when designated.
    enabled: Option<bool>,
    loaded: bool,
    read_at: Option<Instant>,
    in_flight: bool,
}

impl MastManagerState {
    /// The picked chat, or any run of its scheduled task (`chats`: every
    /// chat, where a merged imported task is looked up).
    pub(crate) fn covers(&self, chat: &Chat, chats: &[Chat]) -> bool {
        self.assistant.as_ref().is_some_and(|a| a.covers(chat, chats))
    }

    pub(crate) fn coverage<'a>(&'a self, chats: &'a [Chat]) -> impl Fn(&Chat) -> bool + 'a {
        let covers = self.assistant.as_ref().map(|a| a.coverage(chats));
        move |chat| covers.as_ref().is_some_and(|covers| covers(chat))
    }

    /// The chat the sidebar shows and opens (a task's latest run).
    pub(crate) fn current<'a>(&self, chats: &'a [Chat]) -> Option<&'a Chat> {
        self.assistant.as_ref()?.current(chats)
    }

    /// Whether the Mast Manager is on for this device.
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.unwrap_or(self.assistant.is_some())
    }

    /// A Start, Set or toggle call is waiting on the engine.
    pub(crate) fn busy(&self) -> bool {
        self.in_flight
    }

    /// The Overview slot's state.
    pub(crate) fn slot<'a>(&self, chats: &'a [Chat]) -> MastManagerSlot<'a> {
        if !self.loaded {
            return MastManagerSlot::Loading;
        }
        if !self.enabled() {
            return MastManagerSlot::Off;
        }
        match self.current(chats) {
            Some(chat) => MastManagerSlot::On(chat),
            None => MastManagerSlot::NoChat,
        }
    }

    /// Include designation changes in view invalidation once, independent of
    /// chat count. The load and on/off state count too, so Loading → Off and
    /// Off → on with no chat redraw the Overview slot.
    pub(crate) fn hash_designation(&self, hasher: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        (self.loaded, self.enabled()).hash(hasher);
        self.assistant
            .as_ref()
            .map(|assistant| {
                (
                    &assistant.chat_id,
                    assistant
                        .scheduled_task
                        .as_ref()
                        .map(|task| (&task.task_id, &task.device_id, &task.space_id)),
                )
            })
            .hash(hasher);
    }

    /// Apply an engine reply; `true` when the designation changed.
    pub(crate) fn apply(&mut self, reply: MastManagerReply) -> bool {
        self.loaded = true;
        let changed = reply.assistant != self.assistant || reply.enabled != self.enabled;
        self.assistant = reply.assistant;
        self.enabled = reply.enabled;
        changed
    }

    fn load_due(&self, now: Instant) -> bool {
        !self.loaded
            && !self.in_flight
            && self.read_at.is_none_or(|at| now.duration_since(at) >= LOAD_RETRY)
    }
}

impl AppState {
    pub(crate) fn is_mast_manager(&self, chat_id: &str) -> bool {
        self.chats
            .iter()
            .find(|c| c.id == chat_id)
            .is_some_and(|c| self.mast_manager.covers(c, &self.chats))
    }

    /// The 1 s heartbeat: read the designation until the first read lands.
    pub(crate) fn mast_manager_tick(&mut self, cx: &mut Context<Self>) {
        if self.mast_manager.load_due(Instant::now()) {
            self.refresh_mast_manager(cx);
        }
    }

    pub(crate) fn refresh_mast_manager(&mut self, cx: &mut Context<Self>) {
        self.call_mast_manager(
            methods::GET_MAST_MANAGER,
            serde_json::json!({}),
            cx,
        );
    }

    /// Make `chat_id` the Mast Manager (replacing any other). The row
    /// moves at once; the reply is the truth.
    pub(crate) fn set_mast_manager(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.iter().find(|c| c.id == chat_id) else {
            return;
        };
        if chat.is_background_task_run() {
            return;
        }
        self.mast_manager.assistant = Some(MastManagerDesignation::for_chat(
            chat,
            chrono::Utc::now().timestamp_millis(),
        ));
        self.reconcile_work_outline_watches(cx);
        cx.notify();
        self.call_mast_manager(
            methods::SET_MAST_MANAGER,
            serde_json::json!({ "chatId": chat_id }),
            cx,
        );
    }

    /// Start a new Mast Manager chat (turning it on), or reopen the one a
    /// retry of the same Start made.
    pub(crate) fn start_mast_manager(&mut self, cx: &mut Context<Self>) {
        if self.mast_manager.in_flight {
            return;
        }
        self.call_mast_manager(
            methods::START_MAST_MANAGER,
            serde_json::json!({ "idempotencyKey": uuid::Uuid::new_v4().to_string() }),
            cx,
        );
    }

    /// Turn the Mast Manager on or off for this device. The slot follows at
    /// once; the reply is the truth.
    pub(crate) fn set_mast_manager_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.mast_manager.enabled = Some(enabled);
        self.reconcile_work_outline_watches(cx);
        cx.notify();
        self.call_mast_manager(
            methods::SET_MAST_MANAGER_ENABLED,
            serde_json::json!({ "enabled": enabled }),
            cx,
        );
    }

    pub(crate) fn clear_mast_manager(&mut self, cx: &mut Context<Self>) {
        self.mast_manager.assistant = None;
        self.reconcile_work_outline_watches(cx);
        cx.notify();
        self.call_mast_manager(
            methods::CLEAR_MAST_MANAGER,
            serde_json::json!({}),
            cx,
        );
    }

    fn call_mast_manager(
        &mut self,
        method: &'static str,
        params: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.engine().cloned() else {
            return;
        };
        self.mast_manager.in_flight = true;
        self.mast_manager.read_at = Some(Instant::now());
        cx.spawn(async move |this, cx| {
            let reply = engine
                .client()
                .call_as::<MastManagerReply>(method, params)
                .await;
            this.update(cx, |state, cx| {
                state.mast_manager.in_flight = false;
                match reply {
                    Ok(reply) => {
                        if state.mast_manager.apply(reply) {
                            // The Mast Manager watches every Space's outline.
                            state.reconcile_work_outline_watches(cx);
                            cx.notify();
                        }
                    }
                    // A refused set or clear: re-read so the sidebar matches the engine.
                    Err(_) if method != methods::GET_MAST_MANAGER => {
                        state.refresh_mast_manager(cx);
                    }
                    Err(_) => {}
                }
            })
            .ok();
        })
        .detach();
    }
}

/// Small role labels shared by the overview list and outline, including compact rows.
pub(crate) fn session_badge(
    state: &AppState,
    chat_id: &str,
    theme: &crate::theme::Theme,
) -> Option<gpui::AnyElement> {
    use gpui::IntoElement;
    let mast_manager = state.is_mast_manager(chat_id);
    let current = state.selected_chat.as_deref() == Some(chat_id);
    let label = session_badge_label(mast_manager, current)?;
    Some(
        crate::components::mast_manager_parts::mast_manager_badge(label, mast_manager, theme)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(id: &str) -> Chat {
        serde_json::from_value(serde_json::json!({
            "id": id, "deviceId": "d1", "archived": false, "spaceId": "s1",
            "createdAt": "2026-11-01T00:00:00Z"
        }))
        .unwrap()
    }

    fn reply(chat_id: Option<&str>) -> MastManagerReply {
        MastManagerReply {
            assistant: chat_id.map(|id| MastManagerDesignation::for_chat(&chat(id), 1)),
            enabled: None,
        }
    }

    #[test]
    fn mast_manager_slot_enabled_disabled_and_no_chat() {
        let chats = [chat("c1")];
        let mut state = MastManagerState::default();
        assert_eq!(state.slot(&chats), MastManagerSlot::Loading, "no Start before the first read");

        // Enabled with a chat.
        state.apply(MastManagerReply { enabled: Some(true), ..reply(Some("c1")) });
        assert!(matches!(state.slot(&chats), MastManagerSlot::On(c) if c.id == "c1"));
        // Enabled, but the designated chat is gone: offer Start.
        assert_eq!(state.slot(&[]), MastManagerSlot::NoChat);

        // Disabled: the engine parks the designation.
        state.apply(MastManagerReply { assistant: None, enabled: Some(false) });
        assert_eq!(state.slot(&chats), MastManagerSlot::Off);

        // Enabled with no chat.
        state.apply(MastManagerReply { assistant: None, enabled: Some(true) });
        assert_eq!(state.slot(&chats), MastManagerSlot::NoChat);

        // An engine without the toggle: on when designated, off otherwise.
        state.apply(reply(Some("c1")));
        assert!(matches!(state.slot(&chats), MastManagerSlot::On(_)));
        state.apply(reply(None));
        assert_eq!(state.slot(&chats), MastManagerSlot::Off);

        // The Overview slot while the held chat is open, and while it isn't.
        state.apply(MastManagerReply { enabled: Some(true), ..reply(Some("c1")) });
        assert_eq!(slot_badge(state.slot(&chats), Some("c1")), Some("Mast Manager · Current"));
        assert_eq!(slot_badge(state.slot(&chats), Some("other")), None);
        assert_eq!(slot_badge(state.slot(&chats), None), None);
        assert_eq!(slot_badge(MastManagerSlot::NoChat, Some("c1")), None);

        // The session-row badge, open and not open.
        assert_eq!(session_badge_label(true, true), Some("Mast Manager · Current"));
        assert_eq!(session_badge_label(true, false), Some("Mast Manager"));
        assert_eq!(session_badge_label(false, true), Some("Current"));
        assert_eq!(session_badge_label(false, false), None);
    }

    #[test]
    fn the_subtitle_reads_latest_age_then_need_you() {
        let now = chrono::Utc::now();
        let mut held = chat("c1");
        assert_eq!(digest_subtitle(&held, 0, now), "No messages yet");
        held.last_message_at = Some(now - chrono::Duration::minutes(4));
        assert_eq!(digest_subtitle(&held, 2, now), "Latest · 4m ago · 2 need you");
        held.last_message_at = Some(now);
        assert_eq!(digest_subtitle(&held, 0, now), "Latest · just now");
        assert_eq!(need_you_tag(0), None);
        assert_eq!(need_you_tag(1).as_deref(), Some("1 need you"));
        assert!(need_you_tooltip(2).ends_with("across all Spaces"));
    }

    #[test]
    fn the_fingerprint_follows_load_and_the_switch_without_a_chat() {
        use std::hash::Hasher;
        let print = |state: &MastManagerState| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            state.hash_designation(&mut hasher);
            hasher.finish()
        };
        let mut state = MastManagerState::default();
        let loading = print(&state);
        state.apply(MastManagerReply { assistant: None, enabled: Some(false) });
        let off = print(&state);
        assert_ne!(loading, off, "Loading → Off");
        state.apply(MastManagerReply { assistant: None, enabled: Some(true) });
        assert_ne!(off, print(&state), "Off → on with no chat");
    }

    #[test]
    fn apply_reports_only_changes_and_stops_the_load_retry() {
        let mut state = MastManagerState::default();
        assert!(state.load_due(Instant::now()));
        assert!(!state.apply(reply(None)));
        assert!(!state.load_due(Instant::now()));
        assert!(state.apply(reply(Some("c1"))));
        assert!(state.covers(&chat("c1"), &[]));
        assert!(!state.apply(reply(Some("c1"))));
        assert!(state.apply(reply(None)));
        assert!(!state.covers(&chat("c1"), &[]));
    }
}
