//! Settings → General: the Mast Manager row (its on/off switch), then the
//! chat that holds the role with Open and "Change chat…" (Roles option A).
//!
//! Everything here goes through the Mast Manager RPCs on [`AppState`]: the
//! switch calls `SetMastManagerEnabled`, a pick in "Change chat…" calls
//! `SetMastManager`, and Start calls `StartMastManager`.

use gpui::{Context, Entity, EventEmitter, SharedString, Subscription, Window, div, prelude::*, px};

use crate::components::mast_manager_parts as parts;
use crate::personal_assistant as mast_manager;
use crate::popover;
use crate::settings::widgets;
use crate::state::AppState;
use crate::theme::Theme;

/// The row's description (the mockup's copy).
pub(crate) const DESCRIPTION: &str =
    "One chat on this device that answers across all Spaces and routes work to Space Managers.";
/// Most chats "Change chat…" lists, newest first.
const CHOICES: usize = 12;

#[derive(Debug, Clone)]
pub enum GeneralEvent {
    /// Open the holder chat.
    OpenChat(String),
}

pub struct GeneralPage {
    state: Entity<AppState>,
    scroll: widgets::PageScroll,
    /// "Change chat…" is showing its list.
    choosing: bool,
    _state_sub: Subscription,
}

impl EventEmitter<GeneralEvent> for GeneralPage {}

impl GeneralPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let _state_sub = cx.observe(&state, |_, _, cx| cx.notify());
        Self {
            state,
            scroll: widgets::PageScroll::default(),
            choosing: false,
            _state_sub,
        }
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        let enabled = self.state.read(cx).personal_assistant.enabled();
        self.choosing = false;
        self.state
            .update(cx, |state, cx| state.set_mast_manager_enabled(!enabled, cx));
        cx.notify();
    }

    /// Show the "Change chat…" list (previews).
    #[cfg(feature = "snapshot")]
    pub(crate) fn open_change_list(&mut self, cx: &mut Context<Self>) {
        self.choosing = true;
        cx.notify();
    }

    fn choose(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.choosing = false;
        self.state
            .update(cx, |state, cx| state.set_personal_assistant(&chat_id, cx));
        cx.notify();
    }

    fn on_scroll_hovered(&mut self, hovered: &bool, _: &mut Window, cx: &mut Context<Self>) {
        if self.scroll.set_list_hovered(*hovered) {
            cx.notify();
        }
    }

    /// The chats "Change chat…" offers: live, not a scheduled run, not the
    /// holder, and in a Space or on this device (the engine's rule), newest
    /// first.
    fn choices(&self, holder: Option<&str>, cx: &gpui::App) -> Vec<(String, String, String)> {
        let state = self.state.read(cx);
        let mut chats: Vec<_> = state
            .chats
            .iter()
            .filter(|chat| !chat.archived && !chat.is_background_task_run())
            .filter(|chat| Some(chat.id.as_str()) != holder)
            .filter(|chat| {
                chat.space_id.as_deref().is_some_and(|id| !id.is_empty())
                    || state.local_device_id.as_deref() == Some(chat.device_id.as_str())
            })
            .collect();
        chats.sort_by_key(|chat| std::cmp::Reverse(chat.last_message_at.unwrap_or(chat.created_at)));
        chats
            .into_iter()
            .take(CHOICES)
            .map(|chat| {
                let space = space_label(state, chat.space_id.as_deref());
                (
                    chat.id.clone(),
                    crate::transcript::single_line(chat.title.as_deref().unwrap_or("New session"))
                        .to_string(),
                    space,
                )
            })
            .collect()
    }
}

fn space_label(state: &AppState, space_id: Option<&str>) -> String {
    space_id
        .filter(|id| !id.is_empty())
        .and_then(|id| state.space_row(id))
        .map(|space| space.display_name().to_string())
        .unwrap_or_else(|| "no Space".to_string())
}

/// The holder's meta line: "Holder · <Space or no Space> · latest message <age>".
pub(crate) fn holder_line(
    space: &str,
    last_message_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let latest = match last_message_at {
        Some(at) => match mast_proto::view::format_time_ago(at, now).as_str() {
            "now" => "latest message just now".to_string(),
            ago => format!("latest message {ago} ago"),
        },
        None => "no messages yet".to_string(),
    };
    format!("Holder · {space} · {latest}")
}

impl popover::ScrollRailHost for GeneralPage {
    fn rail_bar(&mut self) -> &mut popover::MenuScrollbarState {
        self.scroll.rail_bar()
    }

    fn rail_scroll(&self) -> Option<gpui::ScrollHandle> {
        self.scroll.rail_scroll()
    }
}

fn text_column(theme: &Theme, title: impl Into<SharedString>, meta: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(widgets::row_title(theme, title))
        .child(widgets::meta_line(
            theme,
            vec![div().child(meta.into()).into_any_element()],
        ))
}

fn small_button(id: &'static str, label: &'static str, theme: &Theme) -> gpui::Stateful<gpui::Div> {
    crate::components::button(
        id,
        label,
        crate::components::ButtonVariant::Secondary,
        crate::components::ButtonSize::Md,
        theme,
    )
    .debug_selector(move || id.into())
}

impl Render for GeneralPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let accent = theme.accent;
        let now = chrono::Utc::now();
        let (enabled, busy, holder) = {
            let state = self.state.read(cx);
            let assistant = &state.personal_assistant;
            let holder = assistant.current(&state.chats).map(|chat| {
                (
                    chat.id.clone(),
                    crate::transcript::single_line(chat.title.as_deref().unwrap_or("New session"))
                        .to_string(),
                    holder_line(&space_label(state, chat.space_id.as_deref()), chat.last_message_at, now),
                )
            });
            (assistant.enabled(), assistant.busy(), holder)
        };

        let switch = div()
            .id("settings-mast-manager-toggle")
            .debug_selector(|| "settings-mast-manager-toggle".into())
            .flex_none()
            .size(px(40.0))
            .flex()
            .items_center()
            .justify_center()
            .role(gpui::Role::Switch)
            .aria_label(mast_manager::ROLE_LABEL)
            .aria_toggled(if enabled { gpui::Toggled::True } else { gpui::Toggled::False })
            .tab_index(0)
            .focus_visible(move |style| style.border_2().border_color(accent))
            .cursor_pointer()
            .child(widgets::toggle_switch(&theme, enabled))
            .on_click(cx.listener(|this, _, _, cx| this.toggle(cx)))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if !event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    this.toggle(cx);
                }
            }));

        let role_row = widgets::card_row(&theme, true)
            .id("settings-mast-manager")
            .debug_selector(|| "settings-mast-manager".into())
            .child(parts::mast_manager_avatar(36.0, !enabled, &theme))
            .child(text_column(&theme, mast_manager::ROLE_LABEL, DESCRIPTION))
            .child(switch);

        let change = small_button("settings-mast-manager-change", "Change chat…", &theme).on_click(
            cx.listener(|this, _, _, cx| {
                this.choosing = !this.choosing;
                cx.notify();
            }),
        );
        let holder_row = enabled.then(|| match &holder {
            Some((chat_id, title, line)) => {
                let open_id = chat_id.clone();
                widgets::card_row(&theme, false)
                    .id("settings-mast-manager-holder")
                    .debug_selector(|| "settings-mast-manager-holder".into())
                    .child(parts::mast_manager_avatar(32.0, false, &theme))
                    .child(text_column(&theme, title.clone(), line.clone()))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .gap(px(8.0))
                            .child(small_button("settings-mast-manager-open", "Open", &theme).on_click(
                                cx.listener(move |_, _, _, cx| {
                                    cx.emit(GeneralEvent::OpenChat(open_id.clone()))
                                }),
                            ))
                            .child(change),
                    )
                    .into_any_element()
            }
            None => {
                let start = if busy {
                    crate::components::button_disabled(
                        "settings-mast-manager-start",
                        mast_manager::START_LABEL,
                        crate::components::ButtonVariant::Primary,
                        crate::components::ButtonSize::Md,
                        &theme,
                        true,
                    )
                } else {
                    parts::mast_manager_start_button(
                        "settings-mast-manager-start",
                        mast_manager::START_LABEL,
                        crate::components::ButtonSize::Md,
                        &theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |state, cx| state.start_mast_manager(cx));
                    }))
                }
                .debug_selector(|| "settings-mast-manager-start".into());
                widgets::card_row(&theme, false)
                    .id("settings-mast-manager-holder")
                    .debug_selector(|| "settings-mast-manager-none".into())
                    .child(parts::mast_manager_avatar(32.0, true, &theme))
                    .child(text_column(
                        &theme,
                        mast_manager::NO_CHAT_LABEL,
                        "Start a new chat for the role, or choose an existing one.",
                    ))
                    .child(div().flex_none().flex().gap(px(8.0)).child(start).child(change))
                    .into_any_element()
            }
        });

        let choices = (enabled && self.choosing).then(|| {
            let rows: Vec<_> = self
                .choices(holder.as_ref().map(|(id, _, _)| id.as_str()), cx)
                .into_iter()
                .map(|(chat_id, title, space)| {
                    let selector = format!("settings-mast-manager-choice-{chat_id}");
                    widgets::card_row(&theme, false)
                        .id(SharedString::from(selector.clone()))
                        .debug_selector(move || selector.clone())
                        .cursor_pointer()
                        .child(text_column(&theme, title, space))
                        .on_click(cx.listener(move |this, _, _, cx| this.choose(chat_id.clone(), cx)))
                        .into_any_element()
                })
                .collect();
            let empty = rows.is_empty();
            div()
                .id("settings-mast-manager-choices")
                .debug_selector(|| "settings-mast-manager-choices".into())
                .flex()
                .flex_col()
                .children(rows)
                .when(empty, |el| {
                    el.child(
                        widgets::card_row(&theme, false)
                            .child(text_column(&theme, "No other chats", "Start a chat first.")),
                    )
                })
        });

        let card = widgets::section_card(&theme)
            .child(role_row)
            .children(holder_row)
            .children(choices);

        let scrollbar = popover::rail(self, "general-page-scrollbar", &theme, cx);
        div()
            .id("general-page-host")
            .relative()
            .size_full()
            .on_hover(cx.listener(Self::on_scroll_hovered))
            .child(
                div()
                    .id("general-page")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll.scroll)
                    .child(
                        widgets::page_column()
                            .child(widgets::page_header(&theme, "General", None))
                            .child(card),
                    ),
            )
            .children(scrollbar)
    }
}

#[cfg(test)]
mod tests {
    use super::holder_line;

    #[test]
    fn the_holder_line_names_the_space_and_the_latest_message() {
        let now = chrono::Utc::now();
        assert_eq!(
            holder_line("no Space", Some(now - chrono::Duration::minutes(4)), now),
            "Holder · no Space · latest message 4m ago"
        );
        assert_eq!(holder_line("Harbor", None, now), "Holder · Harbor · no messages yet");
    }
}
