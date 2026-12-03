//! The right pane's sticky Details tab (roles A4): the Overview's item
//! Details, embedded beside a role chat. Present while the active chat holds
//! a role on an item and roles combine with items. It leads the strip, is
//! never stored in `right_tabs` and is never closed; the Item tab reads
//! "Chat" while it is present, and shows who the chat reports to.
use super::*;
use crate::work_outline::details_panel::{DetailsEvent, WorkItemDetails};

/// The Details tab's item Details and what keeps it alive.
pub(super) struct DetailsTab {
    key: (String, String, String),
    details: Entity<WorkItemDetails>,
    _subscription: Subscription,
}

/// `(space, item)` of the role `chat_id` holds, if any.
fn role_held_by(state: &AppState, chat_id: &str) -> Option<(String, String)> {
    let space_id = state.chats.iter().find(|chat| chat.id == chat_id)?.space_id.clone()?;
    let outline = state.work_outline(&space_id);
    let snapshot = outline.snapshot()?;
    let role = snapshot.standing_roles.iter().find(|role| role.current_chat_id.as_deref() == Some(chat_id))?;
    // The Space Manager's scope is the Space: its tab shows the Space root.
    if role.role == mast_proto::StandingRoleKind::SpaceManager {
        return role
            .is_enabled_space_manager()
            .then(|| (space_id, crate::work_outline::details_panel::SPACE_ROOT_ITEM_ID.to_owned()));
    }
    // Any other Space-scoped role has no item to combine with.
    (role.scope_item_id != space_id).then(|| (space_id, role.scope_item_id.clone()))
}

/// Whether `chat_id` is a role chat shown combined with its item: the
/// "Combine role chats with their item" setting is on and the chat holds a
/// role. A chat that holds no role is never combined.
pub(super) fn combine_role_with_item(state: &AppState, chat_id: &str, setting: bool) -> bool {
    setting && role_held_by(state, chat_id).is_some()
}

impl Shell {
    /// `(space, item)` of the role the active chat holds, when the tab applies.
    pub(super) fn details_tab_target(&self, cx: &App) -> Option<(String, String)> {
        let state = self.state.read(cx);
        if self.active_chat.is_empty() || !combine_role_with_item(state, &self.active_chat, self.settings.combine_role_with_item) {
            return None;
        }
        role_held_by(state, &self.active_chat)
    }

    pub(super) fn details_tab_present(&self, cx: &App) -> bool {
        self.details_tab_target(cx).is_some()
    }

    /// Open the side panel on the Details tab; the combined row's status glyph
    /// calls this.
    pub(crate) fn open_details_tab(&mut self, cx: &mut Context<Self>) {
        if !self.details_tab_present(cx) {
            return;
        }
        self.leave_overview_for_chat(cx);
        self.set_surfaces_open(true, cx);
        self.set_right_active(RightSurface::Details, cx);
        self.chat_item_card.dismiss();
        cx.notify();
    }

    /// The tab's item Details for the active chat's role, created on first use
    /// and dropped when the chat or role changes (or the tab goes away).
    pub(super) fn ensure_details_tab(&mut self, cx: &mut Context<Self>) -> Option<Entity<WorkItemDetails>> {
        let Some((space_id, item_id)) = self.details_tab_target(cx) else {
            self.details_tab = None;
            return None;
        };
        let key = (self.active_chat.clone(), space_id.clone(), item_id.clone());
        if let Some(tab) = self.details_tab.as_ref().filter(|tab| tab.key == key) {
            return Some(tab.details.clone());
        }
        let state = self.state.clone();
        let shell = cx.weak_entity();
        let details = cx.new(|cx| WorkItemDetails::new_embedded(state, shell, space_id, item_id, key.0.clone(), cx));
        let subscription = cx.subscribe(&details, |this, _, event: &DetailsEvent, cx| match event {
            DetailsEvent::Close => this.set_right_active(RightSurface::Item, cx),
            DetailsEvent::OpenChat(chat_id) => this.open_chat(chat_id.clone(), cx),
            DetailsEvent::OpenItem { space_id, item_id } | DetailsEvent::OpenProposals { space_id, item_id } => {
                this.open_work_item_in_overview(space_id.clone(), item_id.clone(), cx)
            }
            DetailsEvent::Notice { text, .. } => this.show_notice(text.clone(), None, cx),
            // TODO(A4 follow-up): the Overview owns the start-chat, PR review,
            // template, Linear and diff flows; the tab hides their buttons.
            _ => {}
        });
        self.details_tab = Some(DetailsTab { key, details: details.clone(), _subscription: subscription });
        Some(details)
    }

    /// The Details tab's body, 420px wide in the usual right pane.
    pub(super) fn render_details_tab_surface(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = self.ensure_details_tab(cx) else {
            return div().size_full().into_any_element();
        };
        let (snapshot, chats) = {
            let state = self.state.read(cx);
            let space_id = details.read(cx).space_id.clone();
            (
                state.work_outline(&space_id).snapshot().cloned(),
                std::sync::Arc::new(chat_item_ui::outline_chats(state)),
            )
        };
        details.update(cx, |details, cx| {
            if details.set_data(snapshot, chats) {
                cx.notify();
            }
        });
        div()
            .id("details-tab")
            .debug_selector(|| "details-tab".into())
            .size_full()
            .min_w_0()
            .child(details)
            .into_any_element()
    }

    /// The sticky first chip while the tab applies.
    pub(super) fn render_details_tab_chip(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.details_tab_present(cx) {
            return None;
        }
        let theme = Theme::of(cx).clone();
        let active = self.resolved_right_active(cx) == RightSurface::Details;
        Some(
            crate::components::shell_parts::panel_tab(&theme, "right-surface-details-tab", "Details", "Details".into(), active)
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_right_active(RightSurface::Details, cx);
                }))
                .into_any_element(),
        )
    }

    /// Leaving the Details tab with an unsaved edit asks "Keep Editing /
    /// Discard" first; on Discard the move goes ahead. `true` = the move is
    /// held back (the question is on its way).
    pub(super) fn guard_leaving_details(&mut self, to: RightSurface, cx: &mut Context<Self>) -> bool {
        if to == RightSurface::Details || self.resolved_right_active(cx) != RightSurface::Details {
            return false;
        }
        let Some(details) = self.details_tab.as_ref().map(|tab| tab.details.clone()) else {
            return false;
        };
        // A hidden tab does not draw, so catch up with the shared draft first.
        details.update(cx, |details, cx| details.sync_shared_draft(cx));
        if !details.read(cx).has_unsaved_draft(cx) {
            return false;
        }
        let shell = cx.weak_entity();
        // Deferred: the question opens a Shell surface, and we are mid-update.
        cx.defer(move |cx| {
            details.update(cx, |details, cx| {
                details.confirm_discard(cx, move |cx| {
                    shell.update(cx, |shell, cx| shell.set_right_active(to, cx)).ok();
                });
            });
        });
        true
    }

    /// Switching to another chat with an unsaved Details edit asks first.
    /// The selection has already moved, so it goes back to the chat the draft
    /// belongs to while "Keep Editing / Discard" is asked; Discard repeats the
    /// switch. `true` = the switch is held back.
    pub(super) fn guard_switching_chat(&mut self, to: &str, cx: &mut Context<Self>) -> bool {
        let Some(details) = self.details_tab.as_ref().map(|tab| tab.details.clone()) else {
            return false;
        };
        // Only a real move: to a chat that exists, off a chat that is open.
        let exists = !to.is_empty() && self.state.read(cx).chats.iter().any(|chat| chat.id == to);
        if self.active_chat.is_empty() || !exists {
            return false;
        }
        details.update(cx, |details, cx| details.sync_shared_draft(cx));
        if !details.read(cx).has_unsaved_draft(cx) {
            return false;
        }
        let (from, to) = (self.active_chat.clone(), to.to_owned());
        let shell = cx.weak_entity();
        let state = self.state.clone();
        cx.defer(move |cx| {
            state.update(cx, |state, cx| state.select_chat(Some(from), cx));
            details.update(cx, |details, cx| {
                details.confirm_discard(cx, move |cx| {
                    shell.update(cx, |shell, cx| shell.open_chat(to, cx)).ok();
                });
            });
        });
        true
    }

    /// "Reports to: <role chat>" for a chat that sits under a role chat.
    pub(super) fn reports_to(&self, chat_id: &str, cx: &App) -> Option<(String, String, &'static str)> {
        let state = self.state.read(cx);
        let chat = state.chats.iter().find(|chat| chat.id == chat_id)?;
        let parent_id = chat.parent_chat_id.clone()?;
        if !combine_role_with_item(state, &parent_id, self.settings.combine_role_with_item) {
            return None;
        }
        let space_id = chat.space_id.as_deref()?;
        let outline = state.work_outline(space_id);
        let snapshot = outline.snapshot()?;
        let role = snapshot
            .standing_roles
            .iter()
            .find(|role| role.current_chat_id.as_deref() == Some(parent_id.as_str()))?;
        let parent = state.chats.iter().find(|chat| chat.id == parent_id)?;
        let kind = match role.role {
            mast_proto::StandingRoleKind::Manager => "Manager",
            mast_proto::StandingRoleKind::Assistant => "Assistant",
            mast_proto::StandingRoleKind::Lead => "Lead",
            mast_proto::StandingRoleKind::Coordinator => "Coordinator",
            mast_proto::StandingRoleKind::SpaceManager => "Space Manager",
            mast_proto::StandingRoleKind::Reviewer => "Reviewer",
            mast_proto::StandingRoleKind::Verifier => "Verifier",
        };
        Some((parent_id, parent.title.clone().unwrap_or_else(|| "New session".to_owned()), kind))
    }
}
