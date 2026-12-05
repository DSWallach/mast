//! Fixed entry points outside overview filters: the Mast Manager's slot
//! (enabled, off, or not started; hover its info icon for the latest
//! digest) and the selected chat.
use super::*;
use crate::components::mast_manager_parts as parts;
use crate::personal_assistant::{self as mast_manager, MastManagerSlot};
use mast_theme::RoleColorKey;

/// Most Spaces the digest card lists a blocker for.
const DIGEST_BLOCKER_SPACES: usize = 3;

/// How long the digest card stays after the pointer leaves the info icon,
/// so the pointer can cross the row into the card.
const DIGEST_LINGER: Duration = Duration::from_millis(250);

/// Whether the Mast Manager slot's digest card shows: while its info icon
/// (or, briefly after, the gap to the card) or the card itself is hovered;
/// `pinned` holds it open for previews. Hovering the rest of the row shows
/// nothing.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct MastManagerHover {
    info: bool,
    /// Bumped on every info-icon hover change; a pending close applies only
    /// if no later change came.
    info_seq: u64,
    card: bool,
    pub(crate) pinned: bool,
}

impl MastManagerHover {
    fn open(self) -> bool {
        self.info || self.card || self.pinned
    }
}

/// [`MastManagerSlot`] with the holder chat owned, for rendering.
enum SlotView {
    Loading,
    Off,
    NoChat,
    On(Box<Chat>),
}

impl Overview {
    pub(super) fn render_top_sessions(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (slot, current) = {
            let state = self.state.read(cx);
            let slot = match state.personal_assistant.slot(&state.chats) {
                MastManagerSlot::Loading => SlotView::Loading,
                MastManagerSlot::Off => SlotView::Off,
                MastManagerSlot::NoChat => SlotView::NoChat,
                MastManagerSlot::On(chat) => SlotView::On(Box::new(chat.clone())),
            };
            let current = state
                .selected_chat_row()
                .filter(|chat| !chat.is_background_task_run())
                .cloned();
            (slot, current)
        };
        let same = {
            let state = self.state.read(cx);
            mast_manager::slot_badge(
                state.personal_assistant.slot(&state.chats),
                current.as_ref().map(|chat| chat.id.as_str()),
            )
            .is_some()
        };
        if self.in_sidebar && theme.ui_style.behavior.compact_overview_navigation {
            let show_slot = self.compact_show_assistant || current.is_none();
            let switcher = div().flex().gap(px(4.0)).children(
                [(false, "Current"), (true, mast_manager::ROLE_LABEL)]
                    .into_iter()
                    .map(|(value, label)| {
                        crate::components::outline_toolbar_button(
                            if value {
                                "compact-assistant"
                            } else {
                                "compact-current"
                            },
                            label.to_string(),
                            show_slot == value,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.compact_show_assistant = value;
                            cx.notify();
                        }))
                    }),
            );
            let card = match current.filter(|_| !show_slot) {
                Some(chat) => self.top_session_card(
                    &chat,
                    "Current session",
                    "overview-current-session",
                    theme,
                    cx,
                ),
                None => self.render_mast_manager_slot(slot, same, theme, cx),
            };
            return div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(switcher)
                .child(card)
                .into_any_element();
        }
        let slot = self.render_mast_manager_slot(slot, same, theme, cx);
        div()
            .id("overview-top-sessions")
            .debug_selector(|| "overview-top-sessions".into())
            .flex()
            .flex_wrap()
            .when(self.in_sidebar, |el| el.flex_col())
            .gap(px(8.0))
            .child(slot)
            .when_some(current.filter(|_| !same), |el, chat| {
                el.child(self.top_session_card(
                    &chat,
                    "Current session",
                    "overview-current-session",
                    theme,
                    cx,
                ))
            })
            .into_any_element()
    }

    /// Open Required Actions and pending proposals across every Space: the
    /// slot's amber count and the Sessions row's subtitle.
    pub(crate) fn mast_manager_need_you(&self, cx: &gpui::App) -> usize {
        use crate::work_outline::required_actions::{RequestScope, needs_you_count};
        use crate::work_outline::required_actions_view::pending_native_inputs;
        let spaces = self.required_action_spaces(cx);
        let native = pending_native_inputs(
            self.state.read(cx),
            &spaces,
            &self.outline_chats,
            &RequestScope::Global,
        );
        needs_you_count(&spaces, native.len())
    }

    /// Each Space's oldest open Required Action, as `(Space, request)`,
    /// oldest first, for at most [`DIGEST_BLOCKER_SPACES`] Spaces.
    pub(crate) fn mast_manager_blockers(&self, cx: &gpui::App) -> Vec<(String, String)> {
        let mut blockers: Vec<_> = self
            .required_action_spaces(cx)
            .into_iter()
            .filter_map(|space| {
                let request = space
                    .snapshot
                    .user_action_requests
                    .iter()
                    .filter(|request| request.is_unresolved())
                    .min_by_key(|request| request.created_at)?;
                Some((
                    request.created_at,
                    space.label.clone(),
                    crate::transcript::single_line(&request.text).to_string(),
                ))
            })
            .collect();
        blockers.sort_by_key(|(at, _, _)| *at);
        blockers
            .into_iter()
            .take(DIGEST_BLOCKER_SPACES)
            .map(|(_, space, text)| (space, text))
            .collect()
    }

    /// The info icon's hover: opens the card at once; closes it after
    /// [`DIGEST_LINGER`] unless the pointer came back or reached the card.
    fn set_mast_manager_info_hover(&mut self, hovered: bool, cx: &mut Context<Self>) {
        let hover = &mut self.mast_manager_hover;
        hover.info_seq = hover.info_seq.wrapping_add(1);
        if hovered {
            if !hover.info {
                hover.info = true;
                cx.notify();
            }
            return;
        }
        let seq = hover.info_seq;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DIGEST_LINGER).await;
            this.update(cx, |this, cx| {
                let hover = &mut this.mast_manager_hover;
                if hover.info_seq == seq && hover.info {
                    hover.info = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Hold the digest card open regardless of the pointer (previews).
    #[cfg(any(test, feature = "snapshot"))]
    pub(crate) fn pin_mast_manager_digest(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.mast_manager_hover.pinned = pinned;
        cx.notify();
    }

    fn render_mast_manager_slot(
        &mut self,
        slot: SlotView,
        same: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let in_sidebar = self.in_sidebar;
        let placeholder = |id: &'static str, title: &'static str| {
            parts::mast_manager_slot_frame(id, false, false, in_sidebar, theme)
                .child(parts::mast_manager_avatar(34.0, true, theme))
                .child(
                    crate::components::overview_session_title()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.text_muted)
                        .child(title),
                )
        };
        match slot {
            SlotView::Loading => {
                placeholder("overview-mast-manager-loading", mast_manager::ROLE_LABEL)
                    .into_any_element()
            }
            SlotView::Off => placeholder("overview-mast-manager-off", mast_manager::OFF_LABEL)
                .child(
                    crate::components::button(
                        "overview-mast-manager-settings",
                        "Settings",
                        crate::components::ButtonVariant::Ghost,
                        crate::components::ButtonSize::Sm,
                        theme,
                    )
                    .debug_selector(|| "overview-mast-manager-settings".into())
                    .on_click(|_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(crate::shell::OpenGeneralSettings), cx);
                    }),
                )
                .into_any_element(),
            SlotView::NoChat => {
                let busy = self.state.read(cx).personal_assistant.busy();
                let start = if busy {
                    crate::components::button_disabled(
                        "overview-mast-manager-start",
                        mast_manager::START_LABEL,
                        crate::components::ButtonVariant::Primary,
                        crate::components::ButtonSize::Sm,
                        theme,
                        true,
                    )
                } else {
                    parts::mast_manager_start_button(
                        "overview-mast-manager-start",
                        mast_manager::START_LABEL,
                        crate::components::ButtonSize::Sm,
                        theme,
                    )
                }
                .debug_selector(|| "overview-mast-manager-start".into());
                placeholder("overview-mast-manager-none", mast_manager::NO_CHAT_LABEL)
                    .child(if busy {
                        start
                    } else {
                        start.on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.state.update(cx, |state, cx| state.start_mast_manager(cx));
                        }))
                    })
                    .into_any_element()
            }
            SlotView::On(chat) => self.render_mast_manager_holder(&chat, same, theme, cx),
        }
    }

    fn render_mast_manager_holder(
        &mut self,
        chat: &Chat,
        same: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        const ID: &str = "overview-assistant";
        let need_you = self.mast_manager_need_you(cx);
        let chat_id = chat.id.clone();
        let reveal_id = chat_id.clone();
        let menu_id = chat_id.clone();
        let full_id = chat_id.clone();
        let full_button = crate::components::overview_session_label(theme)
            .id(SharedString::from(format!("{ID}-full")))
            .debug_selector(|| format!("{ID}-full"))
            .flex_none()
            .hover(|el| el.text_color(theme.accent))
            .child("↗")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.leave_work_item_details(DetailsExit::OpenFullChat(full_id.clone()), cx);
            }));
        // Hover shows the digest card; a click does nothing (it never opens
        // the chat) so the row's own click stays the only way in.
        let info_icon = div()
            .id("overview-mast-manager-info")
            .debug_selector(|| "overview-mast-manager-info".into())
            .flex_none()
            .p(px(3.0))
            .rounded(px(4.0))
            .hover(|el| el.bg(theme.element_hover))
            .child(
                crate::icons::icon(crate::icons::INFO_CIRCLE)
                    .size(px(14.0))
                    .text_color(theme.text_muted),
            )
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.set_mast_manager_info_hover(*hovered, cx);
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation());
        let title = SharedString::from(crate::transcript::single_line(
            chat.title.as_deref().unwrap_or("New session"),
        ));
        let digest = self
            .mast_manager_hover
            .open()
            .then(|| self.render_mast_manager_digest(chat, need_you, theme, cx));
        parts::mast_manager_slot_frame(ID, true, same, self.in_sidebar, theme)
            .when_some(
                crate::components::role_accent_strip(
                    theme.role_strip(RoleColorKey::MastManager),
                    theme,
                ),
                |el, strip| el.child(strip),
            )
            .cursor_pointer()
            .hover(|el| el.bg(theme.element_hover))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.reveal_top_session(&reveal_id, window, cx);
                    } else {
                        this.open_top_session(chat_id.clone(), cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.open_session_menu(menu_id.clone(), event.position, cx);
                    cx.stop_propagation();
                }),
            )
            .child(parts::mast_manager_avatar(34.0, false, theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    // While its chat is open, the "Mast Manager · Current"
                    // badge takes the kicker's line, so the card keeps its width.
                    .child(if same {
                        div()
                            .flex()
                            .child(
                                parts::mast_manager_badge(mast_manager::CURRENT_BADGE, true, theme)
                                    .debug_selector(|| "overview-mast-manager-current".into()),
                            )
                            .into_any_element()
                    } else {
                        parts::mast_manager_kicker(theme).into_any_element()
                    })
                    .child(
                        crate::components::overview_session_title()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text)
                            .child(title),
                    ),
            )
            .children(mast_manager::need_you_tag(need_you).map(|tag| {
                let tip = SharedString::from(mast_manager::need_you_tooltip(need_you));
                parts::mast_manager_need_tag("overview-mast-manager-need-you", tag, theme)
                    .debug_selector(|| "overview-mast-manager-need-you".into())
                    .tooltip(move |_, cx| {
                        cx.new(|_| TextTooltip(tip.clone()))
                            .into()
                    })
            }))
            .child(info_icon)
            .child(full_button)
            .children(digest)
            .into_any_element()
    }

    /// The holder's latest message (labelled "Latest", since it need not
    /// be a digest), each Space's top
    /// blocker, and Open chat.
    fn render_mast_manager_digest(
        &self,
        chat: &Chat,
        need_you: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let popup = theme.for_popup();
        let digest = chat
            .last_message_preview
            .as_deref()
            .map(crate::transcript::single_line)
            .map(|text| text.to_string())
            .unwrap_or_else(|| "No messages yet.".to_string());
        let blockers = self.mast_manager_blockers(cx);
        let open_id = chat.id.clone();
        let card = parts::mast_manager_digest_card(theme)
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.mast_manager_hover.card != *hovered {
                    this.mast_manager_hover.card = *hovered;
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                crate::components::overview_session_detail()
                    .text_color(popup.text_muted)
                    .child(SharedString::from(mast_manager::digest_subtitle(
                        chat,
                        need_you,
                        Utc::now(),
                    ))),
            )
            .child(
                div()
                    .id("overview-mast-manager-digest-text")
                    .debug_selector(|| "overview-mast-manager-digest-text".into())
                    .text_color(popup.text)
                    .line_clamp(4)
                    .child(SharedString::from(digest)),
            )
            .children(blockers.into_iter().map(|(space, blocker)| {
                parts::mast_manager_blocker_line(space, blocker, theme)
            }))
            .child(
                div().flex().justify_end().child(
                    crate::components::button(
                        "overview-mast-manager-open-chat",
                        "Open chat",
                        crate::components::ButtonVariant::Secondary,
                        crate::components::ButtonSize::Sm,
                        theme,
                    )
                    .debug_selector(|| "overview-mast-manager-open-chat".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_top_session(open_id.clone(), cx);
                    })),
                ),
            );
        popover::anchored_hover_card_below("overview-mast-manager-digest-anchor", card.into_any_element())
    }

    fn top_session_card(
        &self,
        chat: &Chat,
        label: &'static str,
        id: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let state = self.state.read(cx);
        let status = state.display_status_for(chat, Utc::now());
        let project = chat
            .space_id
            .as_deref()
            .and_then(|id| state.space_row(id))
            .map(|space| space.display_name().to_string());
        let (_, status_label) = status_style(status);
        let color = crate::status_style::status_style(status.into(), theme.appearance).color;
        let mut detail = vec![status_label.to_string()];
        detail.extend(project);
        detail.extend(chat.branch.clone());
        if self
            .sidebar_scope
            .as_deref()
            .is_some_and(|scope| chat.space_id.as_deref() != Some(scope))
        {
            detail.push("Outside selected Space".into());
        }
        if chat.archived {
            detail.push("Archived".into());
        }
        let chat_id = chat.id.clone();
        let full_id = chat_id.clone();
        let reveal_id = chat_id.clone();
        let menu_id = chat_id.clone();
        let indicator = crate::components::outline_chat_indicator(
            status.into(),
            format!("{id}-status"),
            color,
            theme,
            cx.entity_id(),
            cx,
        );
        let compact = self.in_sidebar && theme.ui_style.behavior.compact_overview_navigation;
        let full_button = crate::components::overview_session_label(theme)
            .id(SharedString::from(format!("{id}-full")))
            .debug_selector(move || format!("{id}-full"))
            .hover(|el| el.text_color(theme.accent))
            .child(if self.in_sidebar { "↗" } else { "Open full chat ↗" })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.leave_work_item_details(DetailsExit::OpenFullChat(full_id.clone()), cx);
            }));
        let mut full_button = Some(full_button);
        div()
            .id(id)
            .debug_selector(move || id.into())
            .when(!self.in_sidebar, |el| el.flex_1())
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .border_1()
            .relative()
            .border_color(theme.border)
            .hover(|el| el.bg(theme.element_hover))
            .cursor_pointer()
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.reveal_top_session(&reveal_id, window, cx);
                    } else {
                        this.open_top_session(chat_id.clone(), cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.open_session_menu(menu_id.clone(), event.position, cx);
                    cx.stop_propagation();
                }),
            )
            .when(!compact, |el| el.child(
                div().flex().items_center().justify_between().gap(px(8.0))
                    .child(crate::components::overview_session_label(theme).flex_1().min_w_0().truncate().child(label))
                    .when(!compact, |el| el.children(full_button.take()))
            ))
            .child(
                div().flex().items_center().gap(px(6.0)).child(indicator)
                    .child(crate::components::overview_session_title().flex_1().min_w_0().truncate()
                        .text_color(theme.text).child(SharedString::from(crate::transcript::single_line(
                            chat.title.as_deref().unwrap_or("New session"),
                        ))))
                    .when(compact, |el| el.children(full_button.take()))
            )
            .child(
                crate::components::overview_session_detail()
                    .truncate()
                    .text_color(color)
                    .child(SharedString::from(detail.join(" · "))),
            )
            .into_any_element()
    }

    pub(super) fn reveal_top_session(&mut self, chat_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let target = OutlineChatReturn { chat_id: chat_id.to_string(), full_route: false };
        self.focus_outline_on_chat(Some(target.clone()), window, cx);
        let key = row_key::chat(chat_id);
        let visible = self.outline.update(cx, |outline, cx| outline.reveal(&key, cx));
        if !visible {
            self.clear_sidebar_filters(cx);
            self.set_sidebar_scope(None, cx);
            if let Some(shell) = self.shell.upgrade() {
                shell.update(cx, |shell, cx| shell.set_space_filter(None, cx));
            }
            self.focus_outline_on_chat(Some(target), window, cx);
        }
    }

    fn open_top_session(&mut self, chat_id: String, cx: &mut Context<Self>) {
        // Opening a chat closes the digest card, so it never covers the chat just opened.
        let hover = &mut self.mast_manager_hover;
        hover.info_seq = hover.info_seq.wrapping_add(1);
        hover.info = false;
        hover.card = false;
        self.leave_work_item_details(DetailsExit::OpenChat(chat_id), cx);
    }

    pub(super) fn open_session_menu(
        &self,
        chat_id: String,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let _ = self.shell.update(cx, |shell, cx| {
            shell.open_overview_chat_menu(chat_id, position, cx)
        });
    }

}
