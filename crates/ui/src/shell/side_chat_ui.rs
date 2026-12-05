//! "Ask on the side": a side chat in the main chat's right pane, with its
//! own composer and an "Absorb into main chat" action. The same pane shows
//! any other chat beside the main one (⌘↩ / ⌘-click, D-70): a *peer* pane
//! with its own composer, an Open action, and no absorb; closing it never
//! archives the chat.
use super::*;
use crate::components::side_chat_parts as parts;

/// Right-pane side chat tabs, keyed by [`RightSurface::SideChat`] handles.
#[derive(Default)]
pub(super) struct SideChatTabs {
    seq: u64,
    pub(super) tabs: std::collections::HashMap<u64, Entity<SideChatPane>>,
    subs: std::collections::HashMap<u64, Subscription>,
}

pub(crate) enum SideChatPaneEvent {
    Close,
    Absorbed(String),
    /// A peer pane's Open: make its chat the main chat.
    Open(String),
}

/// Whether "Absorb into main chat" can run, and why not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Absorb {
    /// The side chat is answering; absorb once it is done.
    Busy,
    /// Every answered exchange is already in the main chat.
    NothingNew,
    Ready(usize),
}

pub(crate) fn absorb_availability(
    entries: &[mast_doc::SessionMessageEntry],
    absorbed_through: Option<&str>,
    busy: bool,
) -> Absorb {
    if busy {
        return Absorb::Busy;
    }
    match mast_doc::side_chat::absorb_batch(entries, absorbed_through) {
        Some(batch) => Absorb::Ready(batch.exchanges.len()),
        None => Absorb::NothingNew,
    }
}

pub(crate) struct SideChatPane {
    state: Entity<AppState>,
    pub(crate) chat_id: String,
    /// An existing chat opened beside the main one, not a side chat of it.
    pub(crate) peer: bool,
    transcript: Entity<Transcript>,
    input: Entity<ComposerInput>,
    focus_pending: bool,
    sending: bool,
    absorbing: bool,
    notice: Option<SharedString>,
    task: Option<Task<()>>,
    _input_events: Subscription,
    _state: Subscription,
}

impl gpui::EventEmitter<SideChatPaneEvent> for SideChatPane {}

impl SideChatPane {
    fn new(state: Entity<AppState>, chat_id: String, peer: bool, cx: &mut Context<Self>) -> Self {
        let transcript = cx.new(|cx| Transcript::for_doc(state.clone(), chat_id.clone(), true, cx));
        // Count as a holder, so the Needs-you origin card or another pane
        // watching the same chat keeps its feed when this one closes.
        state.update(cx, |s, cx| {
            s.acquire_subagent_doc(&chat_id);
            s.watch_subagent_doc(chat_id.clone(), cx)
        });
        let input = cx.new(|cx| {
            ComposerInput::new(
                if peer {
                    "Message this chat…"
                } else {
                    "Ask about this chat…"
                },
                cx,
            )
                .with_text_metrics(13.0, 19.0)
                .with_auto_grow()
        });
        let input_events = cx.subscribe(&input, |this: &mut Self, _, event, cx| match event {
            ComposerInputEvent::Submitted => this.send(cx),
            ComposerInputEvent::Edited => cx.notify(),
            _ => {}
        });
        let state_events = cx.observe(&state, |_, _, cx| cx.notify());
        Self {
            state,
            chat_id,
            peer,
            transcript,
            input,
            // A peer opens beside the chat being worked in: keep focus there.
            focus_pending: !peer,
            sending: false,
            absorbing: false,
            notice: None,
            task: None,
            _input_events: input_events,
            _state: state_events,
        }
    }

    /// The tab and header title: "Side chat", or a peer chat's own title.
    pub(crate) fn title(&self, cx: &App) -> SharedString {
        if !self.peer {
            return "Side chat".into();
        }
        self.state
            .read(cx)
            .chats
            .iter()
            .find(|chat| chat.id == self.chat_id)
            .and_then(|chat| chat.title.clone())
            .unwrap_or_else(|| "New session".to_owned())
            .into()
    }

    fn busy(&self, cx: &App) -> bool {
        matches!(
            self.state.read(cx).indicator_for(&self.chat_id, Utc::now()),
            Indicator::Working | Indicator::AwaitingInput
        )
    }

    fn absorb_state(&self, cx: &App) -> Absorb {
        let state = self.state.read(cx);
        let marker = state
            .chats
            .iter()
            .find(|chat| chat.id == self.chat_id)
            .and_then(|chat| chat.side_absorbed_through.as_deref());
        absorb_availability(state.sub_transcript(&self.chat_id), marker, self.busy(cx))
    }

    /// The side chat's host, for forwardable RPCs.
    fn host(&self, cx: &App) -> Option<String> {
        self.state
            .read(cx)
            .chats
            .iter()
            .find(|chat| chat.id == self.chat_id)
            .map(|chat| chat.device_id.clone())
    }

    /// Send `question` as if typed into the pane.
    pub(crate) fn ask(&mut self, question: String, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_text(question, cx));
        self.send(cx);
    }

    /// Questions always go through the queue: an idle side chat runs it at
    /// once, a busy one after its current answer.
    fn send(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().trim().to_owned();
        if text.is_empty() || self.sending {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.notice = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        let params = queue_params(
            &self.chat_id,
            &uuid::Uuid::new_v4().to_string(),
            &text,
            self.host(cx),
        );
        self.input.update(cx, |input, cx| input.set_text("", cx));
        self.sending = true;
        self.notice = None;
        cx.notify();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::QUEUE_MESSAGE, params).await;
            this.update(cx, |pane, cx| {
                pane.sending = false;
                if let Err(err) = result {
                    pane.input.update(cx, |input, cx| input.set_text(text, cx));
                    pane.notice = Some(format!("Couldn't send: {err}").into());
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn absorb(&mut self, cx: &mut Context<Self>) {
        if self.absorbing || !matches!(self.absorb_state(cx), Absorb::Ready(_)) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.notice = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        let params = serde_json::json!({
            "chatId": self.chat_id,
            "targetDeviceId": self.host(cx),
        });
        self.absorbing = true;
        self.notice = None;
        cx.notify();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::ABSORB_SIDE_CHAT, params)
                .await
                .and_then(|value| {
                    serde_json::from_value::<mast_proto::AbsorbSideChatReply>(value)
                        .map_err(|e| mast_rpc::RpcError::Failed(e.to_string()))
                });
            this.update(cx, |pane, cx| {
                pane.absorbing = false;
                match result {
                    Ok(reply) => cx.emit(SideChatPaneEvent::Absorbed(absorbed_notice(&reply))),
                    Err(err) => pane.notice = Some(format!("Couldn't absorb: {err}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

fn absorbed_notice(reply: &mast_proto::AbsorbSideChatReply) -> String {
    let what = if reply.exchanges == 1 {
        "1 exchange".to_owned()
    } else {
        format!("{} exchanges", reply.exchanges)
    };
    match reply.delivery {
        mast_proto::SideChatDelivery::Run => format!("Sent {what} to the main chat"),
        mast_proto::SideChatDelivery::Queue => format!("Queued {what} in the main chat"),
    }
}

impl SideChatPane {
    /// Warning for harnesses (Antigravity) that can't run read-only.
    fn not_read_only_banner(&self, theme: &Theme, cx: &App) -> Option<gpui::Div> {
        if self.peer {
            return None;
        }
        let harness = self
            .state
            .read(cx)
            .chats
            .iter()
            .find(|chat| chat.id == self.chat_id)
            .and_then(|chat| chat.config.as_ref())
            .map(|config| config.harness)?;
        if mast_proto::side_chat::harness_supports_read_only(harness) {
            return None;
        }
        Some(
            div()
                .debug_selector(|| "side-chat-not-read-only-banner".into())
                .px(px(12.0))
                .py(px(6.0))
                .bg(theme.warning.opacity(0.15))
                .text_size(crate::typography::ui_rems(12.0))
                .text_color(theme.warning)
                .child(SharedString::from(mast_proto::side_chat::NOT_READ_ONLY_WARNING)),
        )
    }
}

impl Render for SideChatPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.input.read(cx).focus_handle(cx), cx);
        }
        let absorb = self.absorb_state(cx);
        let busy = absorb == Absorb::Busy;
        let empty = self.state.read(cx).sub_transcript(&self.chat_id).is_empty() && !self.sending;
        let pane = cx.entity().downgrade();
        let open_pane = pane.clone();
        let peer = self.peer;
        let title = self.title(cx);
        let header = crate::surface_chrome::toolbar(&theme)
            .id("side-chat-header")
            .role(gpui::Role::Toolbar)
            .aria_label("Chat beside")
            .debug_selector(|| "side-chat-header".into())
            .child(
                icon(icons::CHAT_ROUND_LINE)
                    .size(px(14.0))
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .id("side-chat-title")
                    .role(gpui::Role::Heading)
                    .aria_label(title.clone())
                    .debug_selector(|| "side-chat-title".into())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(title),
            )
            .when(peer, |el| {
                el.child(crate::components::shell_parts::header_icon_button(
                    "peer-chat-open",
                    icons::WINDOW_MAXIMIZE,
                    "Open as the main chat",
                    false,
                    &theme,
                    move |_, _, cx| {
                        open_pane
                            .update(cx, |pane, cx| {
                                cx.emit(SideChatPaneEvent::Open(pane.chat_id.clone()))
                            })
                            .ok();
                    },
                )
                .debug_selector(|| "peer-chat-open".into()))
            })
            .when(!peer, |el| el.child(
                parts::side_chat_absorb_button(
                    &theme,
                    if self.absorbing {
                        "Absorbing…"
                    } else {
                        "Absorb into main chat"
                    },
                    matches!(absorb, Absorb::Ready(_)) && !self.absorbing,
                )
                .on_click(cx.listener(|this, _, _, cx| this.absorb(cx))),
            ))
            .child(crate::components::shell_parts::header_icon_button(
                "side-chat-close",
                icons::CLOSE,
                "Close",
                false,
                &theme,
                move |_, _, cx| {
                    pane.update(cx, |_, cx| cx.emit(SideChatPaneEvent::Close))
                        .ok();
                },
            ));
        let status: Option<SharedString> = if busy {
            Some(if peer { "Working…" } else { "Answering…" }.into())
        } else if self.sending {
            Some("Sending…".into())
        } else {
            self.notice.clone()
        };
        let send = crate::components::conversation_send_key(&theme, theme.accent, false, busy)
            .debug_selector(|| "side-chat-send".into())
            .on_click(cx.listener(|this, _, _, cx| this.send(cx)));
        div()
            .id("side-chat-pane")
            .role(gpui::Role::Group)
            .aria_label("Chat beside")
            .size_full()
            .flex()
            .flex_col()
            .debug_selector(|| "side-chat-pane".into())
            .child(header)
            .children(self.not_read_only_banner(&theme, cx))
            .child(if empty {
                let (heading, body) = if peer {
                    ("No messages yet", "Send this chat a message without leaving the main one.")
                } else {
                    (
                        "Ask on the side",
                        "This chat knows everything the main chat does. Nothing here enters the \
                         main chat until you absorb it.",
                    )
                };
                parts::side_chat_empty(&theme, heading, body)
                .flex_1()
                .min_h_0()
                .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.transcript.clone())
                    .into_any_element()
            })
            .children(status.map(|text| parts::side_chat_hint(&theme, text)))
            .child(parts::side_chat_composer(
                &theme,
                self.input.clone().into_any_element(),
                send.into_any_element(),
            ))
    }
}

impl Shell {
    pub(super) fn can_ask_on_side(&self, chat_id: &str, cx: &App) -> bool {
        self.state.read(cx).can_ask_on_side(chat_id)
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_snapshot_side_chat(&mut self, cx: &mut Context<Self>) {
        self.active_chat = "fixture-chat".into();
        self.add_side_chat_surface("fixture-side".into(), cx);
        self.chat_menu.open(ChatMenuState {
            chat_id: "fixture-chat".into(),
            position: gpui::point(px(560.0), px(64.0)),
            page: ChatMenuPage::Root,
            closeable: false,
        });
    }

    /// Create a side chat of `main_id` and open it in the main chat's right
    /// pane, asking `question` first when given.
    pub(super) fn ask_on_side(
        &mut self,
        main_id: String,
        question: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.sidebar_notice = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        if self.state.read(cx).selected_chat.as_deref() != Some(main_id.as_str()) {
            self.open_chat(main_id.clone(), cx);
        }
        let side_id = uuid::Uuid::new_v4().to_string();
        let params =
            serde_json::json!({ "op": "createChat", "chatId": side_id, "sideOf": main_id });
        self.side_chats_task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::MUTATE, params).await;
            this.update(cx, |shell, cx| match result {
                Ok(_) if shell.panel_key(cx) == main_id => {
                    let pane = shell.add_side_chat_surface(side_id, cx);
                    if let Some(question) = question {
                        pane.update(cx, |pane, cx| pane.ask(question, cx));
                    }
                }
                // The user moved on before it was created: nothing will show
                // it, so it must not linger.
                Ok(_) => shell.archive_chat(side_id, cx),
                Err(err) => {
                    shell.sidebar_notice = Some(format!("Couldn't open a side chat: {err}").into());
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    pub(super) fn add_side_chat_surface(
        &mut self,
        side_id: String,
        cx: &mut Context<Self>,
    ) -> Entity<SideChatPane> {
        self.add_chat_pane(side_id, false, cx)
    }

    /// ⌘↩ / ⌘-click on a chat (palette, running popover, rail): open it
    /// beside the main chat, in the right pane (Minimal, Guided) or as the
    /// main window over the dock (Compact, T5). `false` when there is no
    /// other chat to sit beside, so the caller opens it as usual. A chat
    /// already open beside the main one is brought forward.
    pub(crate) fn open_chat_beside(&mut self, chat_id: String, cx: &mut Context<Self>) -> bool {
        if !matches!(self.route, Route::Chat)
            || self.active_chat.is_empty()
            || self.active_chat == chat_id
        {
            return false;
        }
        let key = self.panel_key(cx);
        let open = self.right_tabs.get(&key).and_then(|tabs| {
            tabs.iter().find_map(|surface| match surface {
                RightSurface::SideChat(id)
                    if self
                        .side_chats
                        .tabs
                        .get(id)
                        .is_some_and(|pane| pane.read(cx).peer && pane.read(cx).chat_id == chat_id) =>
                {
                    Some(*id)
                }
                _ => None,
            })
        });
        match open {
            Some(id) => {
                self.set_surfaces_open(true, cx);
                self.set_right_active(RightSurface::SideChat(id), cx);
            }
            None => {
                self.add_chat_pane(chat_id, true, cx);
            }
        }
        cx.notify();
        true
    }

    fn add_chat_pane(
        &mut self,
        chat_id: String,
        peer: bool,
        cx: &mut Context<Self>,
    ) -> Entity<SideChatPane> {
        self.set_surfaces_open(true, cx);
        self.side_chats.seq += 1;
        let id = self.side_chats.seq;
        let state = self.state.clone();
        let pane = cx.new(|cx| SideChatPane::new(state, chat_id, peer, cx));
        let sub = cx.subscribe(&pane, move |this, _, event, cx| match event {
            SideChatPaneEvent::Close => this.close_side_chat(id, cx),
            SideChatPaneEvent::Absorbed(notice) => {
                this.close_side_chat(id, cx);
                this.sidebar_notice = Some(notice.clone().into());
            }
            SideChatPaneEvent::Open(chat_id) => {
                let chat_id = chat_id.clone();
                this.close_side_chat(id, cx);
                this.open_chat(chat_id, cx);
            }
        });
        self.side_chats.tabs.insert(id, pane.clone());
        self.side_chats.subs.insert(id, sub);
        let key = self.panel_key(cx);
        self.right_tabs
            .entry(key)
            .or_default()
            .push(RightSurface::SideChat(id));
        self.set_right_active(RightSurface::SideChat(id), cx);
        pane
    }

    pub(super) fn side_chat_pane(&self, id: u64) -> Option<&Entity<SideChatPane>> {
        self.side_chats.tabs.get(&id)
    }

    /// Closing a side chat archives it: it lives only in this pane. A peer
    /// pane just closes.
    pub(super) fn close_side_chat(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(tabs) = self
            .right_tabs
            .values_mut()
            .find(|tabs| tabs.contains(&RightSurface::SideChat(id)))
        {
            tabs.retain(|surface| *surface != RightSurface::SideChat(id));
        }
        self.drop_side_chat(id, cx);
        let key = self.panel_key(cx);
        self.panels.update(&key, |p| {
            if p.right_active == RightSurface::SideChat(id) {
                p.right_active = RightSurface::Picker;
            }
        });
        self.collapse_surfaces_if_empty(&key, cx);
        cx.notify();
    }

    /// Tear down a side chat tab's pane and archive its chat (a side chat
    /// only; a peer chat stays as it was).
    pub(super) fn drop_side_chat(&mut self, id: u64, cx: &mut Context<Self>) {
        self.side_chats.subs.remove(&id);
        if let Some(pane) = self.side_chats.tabs.remove(&id) {
            let (chat_id, peer) = {
                let pane = pane.read(cx);
                (pane.chat_id.clone(), pane.peer)
            };
            self.state
                .update(cx, |s, _| s.unwatch_subagent_doc(&chat_id));
            if !peer {
                self.archive_chat(chat_id, cx);
            }
        }
    }

    /// Drop the side chats in `main_id`'s pane (that chat is going away).
    pub(super) fn drop_side_chats_of(&mut self, main_id: &str, cx: &mut Context<Self>) {
        let Some(tabs) = self.right_tabs.get_mut(main_id) else {
            return;
        };
        let ids: Vec<u64> = tabs
            .iter()
            .filter_map(|surface| match surface {
                RightSurface::SideChat(id) => Some(*id),
                _ => None,
            })
            .collect();
        tabs.retain(|surface| !matches!(surface, RightSurface::SideChat(_)));
        for id in ids {
            self.drop_side_chat(id, cx);
        }
    }

    /// A side pane whose tab is gone, whose main chat is archived or gone, or
    /// whose side chat was archived elsewhere is closed (and archived): it
    /// could never be reached again. A peer pane closes the same way, but
    /// its chat is never archived for it.
    pub(super) fn reconcile_side_chats(&mut self, cx: &mut Context<Self>) {
        if self.side_chats.tabs.is_empty() {
            return;
        }
        let state = self.state.read(cx);
        let row = |id: &str| state.chats.iter().find(|chat| chat.id == id);
        let stale: Vec<u64> = self
            .side_chats
            .tabs
            .iter()
            .filter(|(id, pane)| {
                let surface = RightSurface::SideChat(**id);
                let Some(main_id) = self
                    .right_tabs
                    .iter()
                    .find(|(_, tabs)| tabs.contains(&surface))
                    .map(|(key, _)| key.as_str())
                else {
                    return true;
                };
                let main_gone = match row(main_id) {
                    Some(main) => main.archived,
                    None => state.chats_synced,
                };
                main_gone || row(&pane.read(cx).chat_id).is_some_and(|side| side.archived)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            for tabs in self.right_tabs.values_mut() {
                tabs.retain(|surface| *surface != RightSurface::SideChat(id));
            }
            self.drop_side_chat(id, cx);
        }
    }

    /// Whether the side chat behind a tab is answering (its tab spins).
    pub(super) fn side_chat_running(&self, id: u64, cx: &App) -> bool {
        self.side_chats
            .tabs
            .get(&id)
            .is_some_and(|pane| pane.read(cx).busy(cx))
    }
}

/// The `QueueMessage` params for a question typed into the pane. The user
/// wrote it, so a quota cap never holds it.
fn queue_params(
    chat_id: &str,
    message_id: &str,
    text: &str,
    host: Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "chatId": chat_id,
        "messageId": message_id,
        "text": text,
        "holdForTurnEnd": true,
        "targetDeviceId": host,
        "origin": "user",
    })
}

/// Preview state: a side chat with two answered questions (the first one
/// absorbed) and the main transcript showing the absorbed pill.
#[cfg(feature = "snapshot")]
pub(crate) fn fixture_side_chat_state(state: &mut AppState, cx: &mut Context<AppState>) {
    let entries = |value: serde_json::Value| -> Vec<mast_doc::SessionMessageEntry> {
        serde_json::from_value(value).unwrap()
    };
    let side = entries(serde_json::json!([
        {"id":"s-u1","role":"user","parts":[{"id":"t","kind":"text","text":"Why did the spacing drift in the first place?"}],"createdAt":1788900100000_i64,"deviceId":"local"},
        {"id":"s-a1","role":"assistant","parts":[{"id":"r","kind":"reasoning","text":"Checking the layout history."},{"id":"x","kind":"tool","call":{"kind":"exec","command":"git log -S gap -- crates/ui"},"resolved":true,"output":"3 commits"},{"id":"t","kind":"text","text":"The caption row used a hard-coded 6px gap while the controls used the theme's control gap, so the two drifted when the compact layout shrank the tokens."}],"createdAt":1788900101000_i64,"deviceId":"local","status":"complete"},
        {"id":"s-u2","role":"user","parts":[{"id":"t","kind":"text","text":"Does that affect the Overview too?"}],"createdAt":1788900102000_i64,"deviceId":"local"},
        {"id":"s-a2","role":"assistant","parts":[{"id":"t","kind":"text","text":"No. The Overview rows take their gap from the same token, so only the sidebar caption was off."}],"createdAt":1788900103000_i64,"deviceId":"local","status":"complete"}
    ]));
    let absorbed = mast_proto::side_chat::absorb_message(&[mast_proto::SideExchange {
        question: "Why did the spacing drift in the first place?".into(),
        answer: "The caption row used a hard-coded 6px gap while the controls used the theme's control gap.".into(),
    }]);
    let main = entries(serde_json::json!([
        {"id":"user","role":"user","parts":[{"id":"text","kind":"text","text":"Review the sidebar spacing."}],"createdAt":1788900000000_i64,"deviceId":"local"},
        {"id":"assistant","role":"assistant","parts":[{"id":"text","kind":"text","text":"I inspected the layout. The controls now align with their captions."}],"createdAt":1788900001000_i64,"deviceId":"local","status":"complete"},
        {"id":"absorbed","role":"user","parts":[{"id":"text","kind":"text","text":absorbed}],"createdAt":1788900104000_i64,"deviceId":"local"},
        {"id":"ack","role":"assistant","parts":[{"id":"text","kind":"text","text":"Noted. I'll keep the caption gap on the control token from now on."}],"createdAt":1788900105000_i64,"deviceId":"local","status":"complete"}
    ]));
    state.devices.push(
        serde_json::from_value(serde_json::json!({
            "id": "local", "name": "This Mac", "platform": "macos",
            "capabilities": [mast_proto::capabilities::SIDE_CHAT_V1],
        }))
        .unwrap(),
    );
    state.chats.push(
        serde_json::from_value(serde_json::json!({
            "id": "fixture-side", "deviceId": "local", "spaceId": "fixture-space",
            "sideOf": "fixture-chat", "sideAbsorbedThrough": "s-a1", "title": "Side chat",
            "archived": false, "createdAt": "2026-09-08T00:00:00Z"
        }))
        .unwrap(),
    );
    state
        .receive_transcript_frame(mast_doc::TranscriptFrame::Reset { reset: main }, cx)
        .unwrap();
    state.set_subagent_snapshot("fixture-side".into(), side);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_side_chat_question_is_queued_as_the_users_own_turn() {
        let params = queue_params("side", "m1", "why?", Some("desk".into()));
        assert_eq!(params["origin"], "user");
        assert_eq!(params["chatId"], "side");
        assert_eq!(params["text"], "why?");
        assert_eq!(params["targetDeviceId"], "desk");
    }
    use mast_doc::{MessagePart, MessageRole, MessageStatus, SessionMessageEntry};

    fn entry(
        id: &str,
        role: MessageRole,
        text: &str,
        status: Option<MessageStatus>,
    ) -> SessionMessageEntry {
        SessionMessageEntry {
            id: id.into(),
            role,
            parts: vec![MessagePart::Text {
                id: "t".into(),
                text: text.into(),
            }],
            created_at: 0,
            device_id: "d".into(),
            status,
            continuation_of: None,
        }
    }

    #[test]
    fn absorb_is_offered_only_for_new_answered_exchanges_while_idle() {
        let entries = vec![
            entry("u1", MessageRole::User, "q", None),
            entry(
                "a1",
                MessageRole::Assistant,
                "a",
                Some(MessageStatus::Complete),
            ),
        ];
        assert_eq!(absorb_availability(&entries, None, false), Absorb::Ready(1));
        assert_eq!(absorb_availability(&entries, None, true), Absorb::Busy);
        assert_eq!(
            absorb_availability(&entries, Some("a1"), false),
            Absorb::NothingNew
        );
        assert_eq!(absorb_availability(&[], None, false), Absorb::NothingNew);
    }

    #[gpui::test]
    fn a_side_chat_pane_opens_in_the_main_chat_and_closing_archives_it(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_UI};
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state
                    .chats
                    .iter_mut()
                    .find(|chat| chat.id == CHAT_UI)
                    .unwrap()
                    .side_of = Some(CHAT_API.into());
            });
            // No engine here: never offered, and never on a side chat.
            assert!(!shell.can_ask_on_side(CHAT_API, cx));
            assert!(!shell.can_ask_on_side(CHAT_UI, cx));
            shell.add_side_chat_surface(CHAT_UI.into(), cx);
            let key = shell.panel_key(cx);
            assert_eq!(key, CHAT_API);
            assert_eq!(shell.right_tabs[&key], [RightSurface::SideChat(1)]);
            assert_eq!(shell.resolved_right_active(cx), RightSurface::SideChat(1));
            assert_eq!(
                shell.right_surface_rows(cx)[0].1,
                SharedString::from("Side chat")
            );
            assert!(!shell.side_chat_running(1, cx));
        });
        cx.run_until_parked();
        shell.update(cx, |shell, cx| {
            let pane = shell.side_chat_pane(1).unwrap().clone();
            pane.update(cx, |_, cx| cx.emit(SideChatPaneEvent::Close));
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, cx| {
            assert!(shell.side_chat_pane(1).is_none());
            assert!(
                shell
                    .right_tabs
                    .get(CHAT_API)
                    .is_none_or(|tabs| tabs.is_empty())
            );
            assert_ne!(shell.resolved_right_active(cx), RightSurface::SideChat(1));
            assert!(shell.mutations.iter().any(|m| m["op"] == "setChatArchived"
                && m["chatId"] == CHAT_UI
                && m["archived"] == true));
            assert!(!shell.mutations.iter().any(|m| m["chatId"] == CHAT_API));
        });
    }

    #[gpui::test]
    fn a_side_pane_that_can_no_longer_be_reached_is_closed_and_archived(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_LOOSE_A, CHAT_UI};
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let archived = |shell: &Shell, id: &str| {
            shell.mutations.iter().any(|m| {
                m["op"] == "setChatArchived" && m["chatId"] == id && m["archived"] == true
            })
        };
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                for id in [CHAT_UI, CHAT_LOOSE_A] {
                    state.chats.iter_mut().find(|chat| chat.id == id).unwrap().side_of =
                        Some(CHAT_API.into());
                }
            });
            shell.add_side_chat_surface(CHAT_UI.into(), cx);
            shell.add_side_chat_surface(CHAT_LOOSE_A.into(), cx);
            // Its tab vanished some other way.
            shell
                .right_tabs
                .get_mut(CHAT_API)
                .unwrap()
                .retain(|surface| *surface != RightSurface::SideChat(1));
            shell.state.update(cx, |_, cx| cx.notify());
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.side_chat_pane(1).is_none());
            assert!(archived(shell, CHAT_UI));
            assert!(shell.side_chat_pane(2).is_some());
        });
        // The main chat is archived: its side panes go with it.
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_API).unwrap().archived = true;
                cx.notify();
            });
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.side_chat_pane(2).is_none());
            assert!(archived(shell, CHAT_LOOSE_A));
            assert!(shell.right_tabs[CHAT_API].is_empty());
        });
    }

    #[gpui::test]
    fn deleting_the_main_chat_archives_its_side_chats(cx: &mut gpui::TestAppContext) {
        use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_UI};
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().side_of =
                    Some(CHAT_API.into());
            });
            shell.add_side_chat_surface(CHAT_UI.into(), cx);
            shell.delete_chat(CHAT_API.into(), cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.side_chat_pane(1).is_none());
            assert!(shell.mutations.iter().any(|m| m["op"] == "setChatArchived"
                && m["chatId"] == CHAT_UI));
        });
    }

    /// T6b / D-70: ⌘↩ on another chat opens it beside the main chat as a
    /// peer pane titled with its own name; closing the pane never archives
    /// it, its Open makes it the main chat, and ⌘↩ on the main chat itself
    /// opens it as usual.
    #[gpui::test]
    fn secondary_open_shows_another_chat_beside_the_main_one(cx: &mut gpui::TestAppContext) {
        use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_UI};
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            assert!(!shell.open_chat_beside(CHAT_API.into(), cx), "not beside itself");
            shell.open_chat_in_overview_pane(CHAT_UI.into(), cx);
            assert_eq!(shell.active_chat, CHAT_API, "the main chat stays");
            assert_eq!(shell.right_tabs[CHAT_API], [RightSurface::SideChat(1)]);
            assert_eq!(shell.resolved_right_active(cx), RightSurface::SideChat(1));
            let pane = shell.side_chat_pane(1).unwrap().read(cx);
            assert!(pane.peer);
            assert_eq!(pane.chat_id, CHAT_UI);
            let title = pane.title(cx);
            assert_ne!(title, SharedString::from("Side chat"));
            assert_eq!(shell.right_surface_rows(cx)[0].1, title);
            // Again: the same pane comes forward, no second tab.
            shell.open_chat_in_overview_pane(CHAT_UI.into(), cx);
            assert_eq!(shell.right_tabs[CHAT_API].len(), 1);
        });
        cx.run_until_parked();
        shell.update(cx, |shell, cx| {
            let pane = shell.side_chat_pane(1).unwrap().clone();
            pane.update(cx, |_, cx| cx.emit(SideChatPaneEvent::Close));
        });
        cx.run_until_parked();
        shell.update(cx, |shell, cx| {
            assert!(shell.side_chat_pane(1).is_none());
            assert!(!shell.mutations.iter().any(|m| m["op"] == "setChatArchived"),
                "closing a peer pane archives nothing");
            shell.open_chat_in_overview_pane(CHAT_UI.into(), cx);
            let pane = shell.side_chat_pane(2).unwrap().clone();
            pane.update(cx, |pane, cx| {
                cx.emit(SideChatPaneEvent::Open(pane.chat_id.clone()))
            });
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.side_chat_pane(2).is_none());
            assert_eq!(shell.active_chat, CHAT_UI, "Open makes it the main chat");
            assert!(!shell.mutations.iter().any(|m| m["op"] == "setChatArchived"));
        });
    }

    /// A peer pane can show the chat that is also selected as the main one:
    /// its sub-watch frames and its close must leave the main view's prepared
    /// rows and replay baseline alone, and its own view reads the sub-watch's.
    #[gpui::test]
    fn a_peer_pane_on_the_selected_chat_keeps_its_main_transcript_cache(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_UI};
        use std::sync::Arc;
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| shell.open_chat_in_overview_pane(CHAT_UI.into(), cx));
        cx.run_until_parked();
        let state = shell.read_with(cx, |shell, _| shell.state.clone());
        let entries = |text: &str| {
            vec![SessionMessageEntry {
                id: "m1".into(),
                role: MessageRole::User,
                parts: vec![MessagePart::Text { id: "m1-t".into(), text: text.into() }],
                created_at: 0,
                device_id: "d".into(),
                status: None,
                continuation_of: None,
            }]
        };
        let prepare = |entries: &[SessionMessageEntry]| {
            let update = mast_doc::TranscriptUpdate {
                frame: mast_doc::TranscriptFrame::reset(entries),
                context_usage: None,
                replay_baseline: Some(mast_doc::TranscriptBaseline::capture(entries)),
            };
            let prepared =
                crate::transcript::TranscriptPreparation::default().prepare(&update).unwrap();
            (update, prepared)
        };
        // The user selects the peer pane's chat as the main chat too.
        let (update, prepared) = prepare(&entries("main"));
        let baseline = state.update(cx, |state, cx| {
            state.selected_chat = Some(CHAT_UI.into());
            state.receive_transcript_update(update, cx).unwrap();
            state.prepared_transcripts.insert(CHAT_UI.into(), prepared.clone());
            state.transcript_baseline(CHAT_UI).cloned().unwrap()
        });
        let main_cache_intact = |state: &AppState| {
            state.prepared_transcripts.get(CHAT_UI).is_some_and(|p| Arc::ptr_eq(p, &prepared))
                && state.transcript_baseline(CHAT_UI).is_some_and(|b| Arc::ptr_eq(b, &baseline))
        };
        // The pane's watch delivers its own prepared frame.
        let sub_entries = entries("pane");
        let (_, sub_prepared) = prepare(&sub_entries);
        state.update(cx, |state, _| {
            state.set_prepared_subagent_snapshot(CHAT_UI.into(), sub_entries, sub_prepared.clone())
        });
        state.read_with(cx, |state, _| {
            assert!(main_cache_intact(state), "the pane's frame overwrote the main cache");
            assert!(state.sub_prepared.get(CHAT_UI).is_some_and(|p| Arc::ptr_eq(p, &sub_prepared)));
            assert!(state.sub_transcript_baseline(CHAT_UI).is_some());
        });
        shell.update(cx, |shell, cx| {
            let pane = shell.side_chat_pane(1).unwrap().clone();
            pane.update(cx, |_, cx| cx.emit(SideChatPaneEvent::Close));
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| assert!(shell.side_chat_pane(1).is_none()));
        state.read_with(cx, |state, _| {
            assert!(!state.sub_prepared.contains_key(CHAT_UI), "the pane's own rows go with it");
            assert!(main_cache_intact(state), "closing the pane dropped the main cache");
        });
    }

    #[test]
    fn absorbed_notice_names_the_delivery() {
        let reply = |delivery, exchanges| mast_proto::AbsorbSideChatReply {
            delivery,
            exchanges,
            absorbed_through: "a".into(),
        };
        assert_eq!(
            absorbed_notice(&reply(mast_proto::SideChatDelivery::Run, 1)),
            "Sent 1 exchange to the main chat"
        );
        assert_eq!(
            absorbed_notice(&reply(mast_proto::SideChatDelivery::Queue, 2)),
            "Queued 2 exchanges in the main chat"
        );
    }
}
