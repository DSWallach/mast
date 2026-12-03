//! Gathers the status bar's inputs (R8) from state; the pure model is
//! `crate::status_bar` and the element is `components::dock_parts::status_bar`.
use super::*;
use crate::status_bar::{StatusBar, StatusBarInput};

impl Shell {
    /// The bar for this frame, or `None` in layouts without one.
    pub(super) fn status_bar_model(&self, cx: &App) -> Option<StatusBar> {
        if !crate::ui_style::current(cx).behavior.status_bar {
            return None;
        }
        let snapshot = self.running_snapshot(cx);
        let builds = self.builds_model(cx);
        let state = self.state.read(cx);
        let mut open = 0;
        for space in &state.spaces {
            let load = state.work_outline(&space.id);
            let Some(outline) = load.snapshot() else {
                continue;
            };
            open += outline
                .user_action_requests
                .iter()
                .filter(|request| request.is_unresolved())
                .count();
            open += outline
                .instruction_proposals
                .iter()
                .filter(|proposal| crate::work_outline::required_actions::is_pending(proposal))
                .count();
        }
        let branch = state
            .selected_chat_row()
            .and_then(|chat| chat.branch.as_deref());
        Some(StatusBar::new(&StatusBarInput {
            running: snapshot.total.saturating_sub(snapshot.finished),
            needs_you: open + snapshot.needs_you,
            builds: builds.as_ref(),
            branch,
            usage: self.menu_bar.usage.as_deref(),
        }))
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
        let settings = div()
            .id("status-bar-settings")
            .debug_selector(|| "status-bar-settings".into())
            .role(gpui::Role::Button)
            .aria_label("Settings")
            .flex_none()
            .size(px(20.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .text_color(theme.text_muted)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg).text_color(text))
            .on_click(cx.listener(|this, _, _, cx| this.open_account_settings(cx)))
            .child(icon(icons::SETTINGS_MINIMALISTIC).size(px(13.0)));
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
