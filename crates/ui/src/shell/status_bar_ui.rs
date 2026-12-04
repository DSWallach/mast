//! Gathers the status bar's inputs (R8) from state; the pure model is
//! `crate::status_bar` and the element is `components::dock_parts::status_bar`.
use super::*;
use crate::status_bar::{StatusBar, StatusBarInput};
use crate::work_outline::required_actions::{RequestScope, SpaceSnapshot};

/// What the bar was last derived from. Rendering compares it each frame
/// and rebuilds the bar only when it differs.
#[derive(PartialEq)]
struct StatusBarKey {
    /// The shell's state fingerprint: chats, running turns, the build queue.
    state: Option<u64>,
    /// Each Space's outline snapshot (a new `Arc` per outline change).
    outlines: Vec<usize>,
    usage: u64,
    branch: Option<String>,
    /// Build rows and running counts can turn on time alone.
    second: i64,
}

pub(super) struct StatusBarCache {
    key: StatusBarKey,
    bar: StatusBar,
}

impl Shell {
    /// The bar for this frame, or `None` in layouts without one. Derived
    /// only when its inputs change; otherwise the last bar is reused.
    pub(super) fn status_bar_model(&self, cx: &App) -> Option<StatusBar> {
        if !crate::ui_style::current(cx).behavior.status_bar {
            return None;
        }
        let state = self.state.read(cx);
        let branch = state
            .selected_chat_row()
            .and_then(|chat| chat.branch.clone());
        let spaces: Vec<SpaceSnapshot> = state
            .spaces
            .iter()
            .filter_map(|space| {
                let load = state.work_outline(&space.id);
                let snapshot = load.snapshot()?.clone();
                Some(SpaceSnapshot {
                    snapshot,
                    space_id: space.id.clone(),
                    label: String::new(),
                })
            })
            .collect();
        let key = StatusBarKey {
            state: self.state_fingerprint,
            outlines: spaces
                .iter()
                .map(|space| std::sync::Arc::as_ptr(&space.snapshot) as usize)
                .collect(),
            usage: self.menu_bar.usage_revision,
            branch,
            second: Utc::now().timestamp(),
        };
        if let Some(cache) = self.status_bar_cache.borrow().as_ref()
            && cache.key == key
        {
            return Some(cache.bar.clone());
        }
        let snapshot = self.running_snapshot(cx);
        let builds = self.builds_model(cx);
        let bar = StatusBar::new(&StatusBarInput {
            running: snapshot.total.saturating_sub(snapshot.finished),
            needs_you: status_bar_needs_you(self.state.read(cx), &spaces),
            builds: builds.as_ref(),
            branch: key.branch.as_deref(),
            usage: self.menu_bar.usage.as_deref(),
        });
        *self.status_bar_cache.borrow_mut() = Some(StatusBarCache {
            key,
            bar: bar.clone(),
        });
        Some(bar)
    }

    /// Settings and the account menu at the status bar's right end: the bar
    /// replaces the sidebar footer that carries them in other layouts.
    pub(super) fn render_status_bar_account(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (user_line, menu_identity) = self.account_menu_lines(cx);
        let user_menu = self.render_user_menu(user_line, menu_identity, theme, cx);
        let hover_bg = theme.glass_hover();
        let text = theme.text;
        let muted = theme.text_muted;
        let settings = div()
            .id("status-bar-settings")
            .group("status-bar-settings")
            .debug_selector(|| "status-bar-settings".into())
            .role(gpui::Role::Button)
            .aria_label("Settings")
            .flex_none()
            .size(px(20.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(Theme::CONTROL_RADIUS))
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(|this, _, _, cx| this.open_account_settings(cx)))
            // An svg does not inherit the parent's text colour.
            .child(
                icon(icons::SETTINGS_MINIMALISTIC)
                    .size(px(13.0))
                    .text_color(muted)
                    .group_hover("status-bar-settings", move |style| style.text_color(text)),
            );
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(settings)
            .child(user_menu)
            .into_any_element()
    }
}

/// The status bar's "N needs you": the Overview pill's number, from the same
/// sources (open requests and proposals across every Space, plus chats with a
/// live native question), not the running popover's awaiting/errored chats.
/// FYI (notices, directive cards) stays out, as the pill counts it apart.
fn status_bar_needs_you(state: &AppState, spaces: &[SpaceSnapshot]) -> usize {
    let chats = super::chat_item_ui::outline_chats(state);
    let native = crate::work_outline::required_actions_view::pending_native_inputs(
        state,
        spaces,
        &chats,
        &RequestScope::Global,
    );
    crate::work_outline::directive_routes::needs_you_split(spaces, native.len()).waiting
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mast_proto::work_outline_user_actions::{UserActionKind, UserActionPriority};

    use super::*;
    use crate::work_outline::required_actions::fixture::request;
    use crate::work_outline::store::fixture_ids::{API, CHAT_API, CHAT_UI, UI};

    #[test]
    fn needs_you_counts_what_the_overview_pill_counts() {
        let mut blocking = request("b", "s1", API, CHAT_API, "Which provider?");
        blocking.priority = Some(UserActionPriority::Blocking);
        let mut notice = request("n", "s1", UI, CHAT_UI, "D-57 confirmed itself");
        notice.kind = Some(UserActionKind::Notice);
        let mut snapshot = crate::work_outline::store::fixture_snapshot("s1");
        snapshot.user_action_requests =
            vec![blocking, request("ask", "s1", UI, CHAT_UI, "Ok?"), notice];
        let spaces = vec![SpaceSnapshot {
            space_id: "s1".into(),
            label: String::new(),
            snapshot: Arc::new(snapshot),
        }];
        let state = AppState::new();
        let native = crate::work_outline::required_actions_view::pending_native_inputs(
            &state,
            &spaces,
            &[],
            &RequestScope::Global,
        );
        assert_eq!(
            status_bar_needs_you(&state, &spaces),
            crate::work_outline::directive_routes::needs_you_split(&spaces, native.len()).waiting,
        );
        assert_eq!(
            status_bar_needs_you(&state, &spaces),
            2,
            "the two asks count; the FYI notice does not"
        );
    }
}
