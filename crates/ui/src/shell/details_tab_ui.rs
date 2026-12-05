//! The right pane's sticky Item tab: the Overview's item Details, embedded
//! beside the active chat (`WorkItemDetails::new_embedded`). Present while
//! the chat has an item (the item of the role it holds, else the item it is
//! assigned to), the same for every chat kind and layout. It leads the strip,
//! is never stored in `right_tabs` and is never closed. The chat's own facts
//! live in the header's Chat info popover (`chat_item_ui.rs`); the item's
//! pull requests, its own and its chats', show here (D-161).
use std::sync::Arc;

use super::*;
use crate::work_outline::details_panel::{DetailsEvent, WorkItemDetails};
use crate::work_outline::model::OutlineChat;

/// The Item tab's item Details and what keeps it alive.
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
    // Any other Space-scoped role has no item of its own.
    (role.scope_item_id != space_id).then(|| (space_id, role.scope_item_id.clone()))
}

/// `(space, item)` the Item tab shows for `chat_id`: the item of the role it
/// holds, else the item it is assigned to.
pub(super) fn item_tab_target(state: &AppState, chat_id: &str) -> Option<(String, String)> {
    if let Some(held) = role_held_by(state, chat_id) {
        return Some(held);
    }
    let chat = state.chats.iter().find(|chat| chat.id == chat_id)?;
    let space_id = chat.space_id.as_deref()?;
    let outline = state.work_outline(space_id);
    let item_id = crate::chat_work_context::assigned_item(outline.snapshot()?, chat_id)?;
    Some((space_id.to_owned(), item_id.to_owned()))
}

/// The role a parent chat holds, as "Reports to" names it.
fn role_kind_label(kind: mast_proto::StandingRoleKind) -> &'static str {
    match kind {
        mast_proto::StandingRoleKind::Manager => "Manager",
        mast_proto::StandingRoleKind::Assistant => "Assistant",
        mast_proto::StandingRoleKind::Lead => "Lead",
        mast_proto::StandingRoleKind::Coordinator => "Coordinator",
        mast_proto::StandingRoleKind::SpaceManager => "Space Manager",
        mast_proto::StandingRoleKind::Reviewer => "Reviewer",
        mast_proto::StandingRoleKind::Verifier => "Verifier",
    }
}

impl Shell {
    /// `(space, item)` of the active chat's Item tab, when it has one.
    pub(super) fn details_tab_target(&self, cx: &App) -> Option<(String, String)> {
        if self.active_chat.is_empty() {
            return None;
        }
        item_tab_target(self.state.read(cx), &self.active_chat)
    }

    /// Whether the active chat has an Item tab.
    pub(crate) fn item_tab_present(&self, cx: &App) -> bool {
        self.details_tab_target(cx).is_some()
    }

    /// The tab's item Details for the active chat, created on first use and
    /// dropped when the chat or its item changes (or the tab goes away).
    pub(super) fn ensure_details_tab(&mut self, cx: &mut Context<Self>) -> Option<Entity<WorkItemDetails>> {
        let Some((space_id, item_id)) = self.details_tab_target(cx) else {
            self.details_tab = None;
            return None;
        };
        let key = (self.active_chat.clone(), space_id.clone(), item_id.clone());
        if let Some(tab) = self.details_tab.as_ref().filter(|tab| tab.key == key) {
            return Some(tab.details.clone());
        }
        // The action bar's "Review this work" needs the item chats' targets.
        for chat_id in self.item_chat_ids(&space_id, &item_id, cx) {
            self.load_branch_review_target(chat_id, cx);
        }
        let state = self.state.clone();
        let shell = cx.weak_entity();
        let details = cx.new(|cx| WorkItemDetails::new_embedded(state, shell, space_id, item_id, key.0.clone(), cx));
        let subscription = cx.subscribe(&details, |this, _, event: &DetailsEvent, cx| this.handle_item_tab_event(event, cx));
        self.details_tab = Some(DetailsTab { key, details: details.clone(), _subscription: subscription });
        Some(details)
    }

    fn item_chat_ids(&self, space_id: &str, item_id: &str, cx: &App) -> Vec<String> {
        self.state
            .read(cx)
            .work_outline(space_id)
            .snapshot()
            .and_then(|snapshot| snapshot.items.iter().find(|item| item.id == item_id))
            .map(|item| item.chat_ids.clone())
            .unwrap_or_default()
    }

    /// What the Item tab's Details ask of the Shell: the same flows the
    /// Overview page runs, so every button in the tab works in place.
    fn handle_item_tab_event(&mut self, event: &DetailsEvent, cx: &mut Context<Self>) {
        match event {
            DetailsEvent::Close => self.set_surfaces_open(false, cx),
            DetailsEvent::OpenChat(chat_id) => self.open_chat(chat_id.clone(), cx),
            DetailsEvent::OpenItem { space_id, item_id } | DetailsEvent::OpenProposals { space_id, item_id } => {
                self.open_work_item_in_overview(space_id.clone(), item_id.clone(), cx)
            }
            DetailsEvent::ReassociateChat { space_id, chat_id, work_item_id } => {
                let outline = self.ensure_overview_page(cx).read(cx).outline_entity();
                outline.update(cx, |outline, cx| outline.reassociate_chat(space_id, chat_id, work_item_id.clone(), cx));
            }
            DetailsEvent::SetRole { space_id, item_id, choice } => {
                let (space_id, item_id, choice) = (space_id.clone(), item_id.clone(), *choice);
                self.open_set_role(&space_id, &item_id, choice, cx);
            }
            DetailsEvent::StartChat { space_id, item_id } => {
                let page = self.ensure_overview_page(cx);
                if let Err(notice) =
                    page.update(cx, |overview, cx| overview.start_chat_for_item(space_id.clone(), item_id.clone(), cx))
                {
                    self.show_notice(notice, None, cx);
                }
            }
            DetailsEvent::StartPrReview { space_id, item_id, action } => {
                let page = self.ensure_overview_page(cx);
                if let Err(notice) = page.update(cx, |overview, cx| {
                    overview.start_pr_review_for_item(space_id.clone(), item_id.clone(), *action, cx)
                }) {
                    self.show_notice(notice, None, cx);
                }
            }
            DetailsEvent::NewFromTemplate { space_id, template_id } => {
                let mut flow = crate::work_outline::outline_view::templates::TemplateFlow::new(space_id.clone(), None);
                flow.template_id = template_id.clone();
                self.open_overview(cx);
                let outline = self.ensure_overview_page(cx).read(cx).outline_entity();
                outline.update(cx, |outline, cx| outline.request_new_from_template(flow, cx));
            }
            DetailsEvent::Notice { text, .. } => self.show_notice(text.clone(), None, cx),
            DetailsEvent::OpenDirectiveDiff { space_id, item_id } => {
                self.open_directive_diff(space_id.clone(), item_id.clone(), cx)
            }
            DetailsEvent::AddLinearIssues { space_id, item_id } => {
                self.open_overview(cx);
                let page = self.ensure_overview_page(cx);
                if let Err(notice) =
                    page.update(cx, |overview, cx| overview.open_project_issue_picker(space_id.clone(), item_id.clone(), cx))
                {
                    self.show_notice(notice, None, cx);
                }
            }
        }
    }

    /// Every chat as the tab's Details read them, with each chat's model and
    /// first PR for the Chats rows.
    fn item_tab_outline_chats(&self, cx: &App) -> Arc<Vec<OutlineChat>> {
        let state = self.state.read(cx);
        let mut chats = chat_item_ui::outline_chats(state);
        for chat in &mut chats {
            let Some(row) = state.chats.iter().find(|row| row.id == chat.id) else { continue };
            chat.harness = Some(
                crate::chat_metadata::chat_model_summary(row).0.unwrap_or_else(|| "default model".to_owned()),
            );
            chat.pr_number = self
                .chat_header_links
                .get(&chat.id)
                .and_then(|entry| entry.status.as_ref())
                .and_then(|status| crate::chat_metadata::HeaderLinks::from_status(status).prs.first().map(|pr| pr.number));
        }
        Arc::new(chats)
    }

    /// The item's pull requests for the tab (D-161): its own links and its
    /// chats', merged in the UI. Fetches the chats' link status and the PR
    /// statuses it lacks.
    fn item_tab_prs(&mut self, space_id: &str, item_id: &str, cx: &mut Context<Self>) -> Vec<mast_proto::PullRequestRef> {
        let chat_ids = self.item_chat_ids(space_id, item_id, cx);
        for chat_id in &chat_ids {
            self.ensure_chat_header_links(chat_id.clone(), cx);
        }
        let prs = {
            let state = self.state.read(cx);
            let outline = state.work_outline(space_id);
            let Some(snapshot) = outline.snapshot() else { return Vec::new() };
            let chats = chat_ids.iter().map(|id| {
                (
                    state.chats.iter().find(|chat| &chat.id == id).and_then(|chat| chat.linked_pr_url.as_deref()),
                    self.chat_header_links.get(id).and_then(|entry| entry.status.as_ref()),
                )
            });
            crate::github::item_tab_pull_requests(snapshot, item_id, chats)
        };
        for pr in &prs {
            crate::github::store::request_status(&self.state, pr, false, cx);
        }
        prs
    }

    /// The Item tab's body, 420px wide in the usual right pane.
    pub(super) fn render_details_tab_surface(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = self.ensure_details_tab(cx) else {
            return div().size_full().into_any_element();
        };
        let (space_id, item_id) = {
            let details = details.read(cx);
            (details.space_id.clone(), details.item_id.clone())
        };
        let prs = self.item_tab_prs(&space_id, &item_id, cx);
        let snapshot = self.state.read(cx).work_outline(&space_id).snapshot().cloned();
        let chats = self.item_tab_outline_chats(cx);
        details.update(cx, |details, cx| {
            let data = details.set_data(snapshot, chats);
            if details.set_item_prs(prs) || data {
                cx.notify();
            }
        });
        // The tab root keeps the panel's focus, so `t` here opens the Tracker.
        let focus = self.team_panel_focus(cx);
        let tracked = focus.clone();
        div()
            .id("details-tab")
            .debug_selector(|| "details-tab".into())
            .size_full()
            .min_w_0()
            .track_focus(&focus)
            .key_context("TeamPanel")
            .on_action(cx.listener(move |this, _: &OpenTeamTabFromPanel, window, cx| {
                if tracked.is_focused(window) {
                    this.open_team_tab(cx);
                } else {
                    cx.propagate();
                }
            }))
            .child(details)
            .into_any_element()
    }

    /// The sticky first chip while the chat has an item, with the Needs-you
    /// dot while the item waits on the user.
    pub(super) fn render_item_tab_chip(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.item_tab_present(cx) {
            return None;
        }
        let theme = Theme::of(cx).clone();
        let active = self.resolved_right_active(cx) == RightSurface::Item;
        let needs_you = self
            .chat_item_facts(&self.active_chat.clone(), cx)
            .and_then(|facts| facts.item)
            .is_some_and(|item| item.attention_count() + item.question_count() > 0);
        Some(
            crate::components::shell_parts::panel_tab(&theme, "right-surface-item-tab", "Item", "Item".into(), active)
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_right_active(RightSurface::Item, cx);
                }))
                .when(needs_you, |el| {
                    el.child(
                        div()
                            .debug_selector(|| "right-surface-item-dot".into())
                            .child(crate::status_style::indicator_for_theme(crate::status_style::Status::Waiting, &theme)),
                    )
                })
                .into_any_element(),
        )
    }

    /// Leaving the Item tab with an unsaved edit asks "Keep Editing /
    /// Discard" first; on Discard the move goes ahead. `true` = the move is
    /// held back (the question is on its way).
    pub(super) fn guard_leaving_details(&mut self, to: RightSurface, cx: &mut Context<Self>) -> bool {
        if to == RightSurface::Item || self.resolved_right_active(cx) != RightSurface::Item {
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

    /// Switching to another chat with an unsaved Item tab edit asks first.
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

    /// "Reports to": the chat's parent chat, named by the role it holds
    /// (else "Parent chat"). `None` for a top-level chat.
    pub(super) fn reports_to(&self, chat_id: &str, cx: &App) -> Option<(String, String, &'static str)> {
        let state = self.state.read(cx);
        let chat = state.chats.iter().find(|chat| chat.id == chat_id)?;
        let parent_id = chat.parent_chat_id.clone()?;
        let parent = state.chats.iter().find(|chat| chat.id == parent_id)?;
        let kind = chat
            .space_id
            .as_deref()
            .and_then(|space_id| {
                let outline = state.work_outline(space_id);
                let snapshot = outline.snapshot()?;
                snapshot
                    .standing_roles
                    .iter()
                    .find(|role| role.current_chat_id.as_deref() == Some(parent_id.as_str()))
                    .map(|role| role_kind_label(role.role))
            })
            .unwrap_or("Parent chat");
        Some((parent_id.clone(), parent.title.clone().unwrap_or_else(|| "New session".to_owned()), kind))
    }
}
