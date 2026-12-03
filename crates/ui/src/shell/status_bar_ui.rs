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
}
