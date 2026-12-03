//! The Manager section of a project's Details (W5-T4b): who the Manager is,
//! its settings, **Use Existing Chat** for a vacant slot, **Hand Off** for an
//! occupied one, and the hand-off history. User path only: the person at the
//! app drives it; an agent route is a separate follow-up.
//!
//! Everything shown comes from the project's `StandingRole` in the Work
//! Outline snapshot the panel already holds, so the section reads nothing of
//! its own and the Overview list is not involved. Adoption is
//! `AdoptManagerChat`; Hand Off is `HandOffOrchestrator` on the holder, the
//! same transfer the chat's hand-off dialog uses, so workers, wakes and
//! Manager status move to the successor in one step.
use gpui::{AnyElement, Context, div, prelude::*, px};
use mast_proto::{AdoptManagerChatParams, HandOffOrchestratorParams, StandingRole, StandingRoleKind, StandingRoleState};

use super::super::actions::new_operation_id;
use super::super::model::OutlineChat;
use super::super::store::WorkOutlineSnapshot;
use super::{WorkItemDetails, DetailsEvent, fallback_chain_lines, hand_off_log_lines};
use crate::theme::Theme;

/// Most chats the Use Existing Chat picker lists, newest activity first.
const MAX_CANDIDATES: usize = 8;

#[derive(Default)]
pub(super) struct ManagerState {
    /// The Use Existing Chat picker is open.
    picking: bool,
    /// Hand Off asked "are you sure" for this holder and shows what the
    /// successor is told. Naming the holder keeps a later confirm from
    /// targeting a chat that has since been replaced.
    confirming_hand_off: Option<String>,
    /// The holder a hand-off was last sent for. Hand Off stays hidden until
    /// the snapshot shows another holder, so a second click cannot hand off
    /// the same chat twice.
    handed_off: Option<String>,
    /// An adopt or hand-off is in flight; the buttons wait for it.
    busy: bool,
    error: Option<String>,
}

/// What the section shows for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ManagerView {
    /// The holder's chat; `None` while the slot is vacant.
    pub holder: Option<String>,
    pub holder_title: Option<String>,
    /// "Running", "Hand-off in progress" or "Vacant".
    pub state: &'static str,
    pub read_only: bool,
    /// The Worker model the project's workers start on, as the resolver reads it
    /// (the same value as the Models Worker row), and its source badge.
    pub worker_model: String,
    pub worker_source: String,
    pub fallback: Vec<String>,
    pub history: Vec<String>,
}

pub(super) fn manager_view(snapshot: &WorkOutlineSnapshot, project_id: &str, chats: &[OutlineChat]) -> ManagerView {
    let role = snapshot.standing_role(StandingRoleKind::Manager, project_id);
    let title_of = |id: &str| chats.iter().find(|chat| chat.id == id).map(|chat| chat.title.clone()).filter(|t| !t.trim().is_empty());
    let holder = role.and_then(|role| role.current_chat_id.clone());
    let worker = super::models_section::worker_model_chip(snapshot, project_id);
    ManagerView {
        holder_title: holder.as_deref().and_then(&title_of),
        state: match (&holder, role.map(|role| role.state)) {
            (None, _) => "Vacant",
            (Some(_), Some(StandingRoleState::HandingOff)) => "Hand-off in progress",
            _ => "Running",
        },
        read_only: StandingRole::manager_runs_read_only(role),
        worker_model: worker.text,
        worker_source: worker.badge,
        fallback: fallback_chain_lines(role.map(|role| role.fallback_chain.as_slice()).unwrap_or_default()),
        history: hand_off_log_lines(role, |id| title_of(id)),
        holder,
    }
}

/// Chats that may become the project's Manager: live, in this Space, not a
/// worker, not a side chat or scheduled run (`ordinary` says so, from the chat
/// rows), and not holding or having held a role. Newest activity first.
pub(super) fn adoptable_chats(snapshot: &WorkOutlineSnapshot, chats: &[OutlineChat], space_id: &str, ordinary: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    let in_a_role = |id: &str| snapshot.standing_roles.iter().any(|role| role.chain.iter().any(|chat| chat == id));
    let mut rows: Vec<&OutlineChat> = chats
        .iter()
        .filter(|chat| chat.space_id.as_deref() == Some(space_id) && !chat.archived && chat.parent_chat_id.is_none() && !in_a_role(&chat.id) && ordinary(&chat.id))
        .collect();
    rows.sort_by(|a, b| b.activity.cmp(&a.activity).then_with(|| a.id.cmp(&b.id)));
    rows.into_iter().take(MAX_CANDIDATES).map(|chat| (chat.id.clone(), chat.title.clone())).collect()
}

/// What the successor is told when the user hands the Manager off from here.
pub(super) fn hand_off_summary(project_title: &str) -> String {
    format!("Continue as the Manager of \u{201c}{project_title}\u{201d}. Read the manager-status artifact and the project's queue, then carry on where the previous Manager stopped.")
}

pub(super) fn hand_off_params(holder_chat_id: &str, project_title: &str, operation_id: String) -> HandOffOrchestratorParams {
    HandOffOrchestratorParams {
        chat_id: holder_chat_id.to_owned(),
        summary: hand_off_summary(project_title),
        operation_id,
        archive: Some(true),
        harness: None,
        model: None,
        reasoning: None,
        model_options: Default::default(),
    }
}

impl WorkItemDetails {
    fn begin_adopt(&mut self, chat_id: String, cx: &mut Context<Self>) {
        if self.manager.busy {
            return;
        }
        self.manager.busy = true;
        self.manager.error = None;
        let task = self.state.read(cx).work_outline_actions().adopt_manager_chat(AdoptManagerChatParams {
            project_item_id: self.item_id.clone(),
            chat_id,
            operation_id: new_operation_id(),
            target_device_id: None,
            role: None,
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.manager.busy = false;
                match result {
                    Ok(_) => this.manager.picking = false,
                    Err(error) => this.manager.error = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn begin_hand_off(&mut self, holder: String, cx: &mut Context<Self>) {
        if self.manager.busy || self.manager.confirming_hand_off.as_deref() != Some(holder.as_str()) {
            return;
        }
        let title = self.item().map(|item| item.title.clone()).unwrap_or_default();
        self.manager.busy = true;
        self.manager.error = None;
        let task = self.state.read(cx).work_outline_actions().hand_off_orchestrator(hand_off_params(&holder, &title, new_operation_id()));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.manager.busy = false;
                match result {
                    Ok(_) => {
                        this.manager.confirming_hand_off = None;
                        this.manager.handed_off = Some(holder);
                    }
                    Err(error) => this.manager.error = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_manager_section(&mut self, snapshot: &WorkOutlineSnapshot, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.item().is_some_and(|item| item.is_project) {
            return None;
        }
        let view = manager_view(snapshot, &self.item_id, &self.chats);
        let summary = vec![crate::components::SummaryChip::neutral(view.state)];
        Some(self.section("manager", "Manager", summary, false, theme, cx, |this, cx| {
            let line = |id: &'static str, text: String| {
                crate::components::outline_execution_line(text, 11.0, theme.text, theme).debug_selector(move || id.into())
            };
            let faint = |id: &'static str, text: String| {
                crate::components::outline_execution_line(text, 11.0, theme.text_faint, theme).debug_selector(move || id.into())
            };
            let mut section = crate::components::outline_section("project-manager", theme);
            let holder_text = match (&view.holder, &view.holder_title) {
                (None, _) => "No Manager yet".to_owned(),
                (Some(_), Some(title)) => format!("{title} \u{2014} {}", view.state),
                (Some(_), None) => format!("Manager chat \u{2014} {}", view.state),
            };
            section = section.child(line("project-manager-holder", holder_text));
            if let Some(holder) = view.holder.clone() {
                let open = holder.clone();
                section = section.child(
                    crate::components::outline_detail_row(theme).child(
                        crate::work_outline::hints::details_button("project-manager-open", "Open Manager chat", theme)
                            .debug_selector(|| "project-manager-open".into())
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(DetailsEvent::OpenChat(open.clone())))),
                    ),
                );
            }
            section = section
                .child(line("project-manager-read-only", format!("Runs read-only: {}", if view.read_only { "on" } else { "off" })))
                .child(
                    crate::components::outline_detail_row(theme)
                        .flex_wrap()
                        .debug_selector(|| "project-manager-worker-model".into())
                        .child(crate::components::outline_execution_line(
                            format!("Worker model: {}", view.worker_model),
                            11.0,
                            theme.text,
                            theme,
                        ))
                        .child(crate::components::outline_execution_line(view.worker_source.clone(), 10.0, theme.text_faint, theme))
                        .child(
                            crate::components::outline_small_button("project-manager-worker-model-source", "Open source", theme)
                                .debug_selector(|| "project-manager-worker-model-source".into())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reveal_section("models", cx);
                                    cx.notify();
                                })),
                        ),
                )
                .child(line(
                    "project-manager-fallback",
                    if view.fallback.is_empty() { "Fallback chain: none".to_owned() } else { format!("Fallback chain: {}", view.fallback.join("; ")) },
                ))
                .child(faint("project-manager-settings-note", "Change these in the Settings tab of the Manager's chat. They apply from its next run.".into()));
            let busy = this.manager.busy;
            match view.holder.clone() {
                None => {
                    let picking = this.manager.picking;
                    section = section.child(
                        crate::components::outline_detail_row(theme).child(
                            crate::work_outline::hints::details_button("project-manager-use-existing", if picking { "Cancel" } else { "Use Existing Chat\u{2026}" }, theme)
                                .debug_selector(|| "project-manager-use-existing".into())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.manager.picking = !this.manager.picking;
                                    this.manager.error = None;
                                    cx.notify();
                                })),
                        ),
                    );
                    if picking {
                        let rows = this.state.read(cx).chats.clone();
                        let candidates = adoptable_chats(snapshot, &this.chats, &this.space_id, |id| {
                            rows.iter().find(|row| row.id == id).is_none_or(|row| row.side_of.is_none() && row.scheduled_task.is_none())
                        });
                        if candidates.is_empty() {
                            section = section.child(faint("project-manager-no-candidates", "No ordinary chat in this Space can become the Manager.".into()));
                        }
                        let mut choices = div().flex().flex_wrap().gap(px(4.0));
                        for (ix, (id, title)) in candidates.into_iter().enumerate() {
                            let selector = format!("project-manager-adopt:{id}");
                            choices = choices.child(
                                crate::components::outline_destination_choice(400 + ix, title, false, theme)
                                    .debug_selector(move || selector.clone())
                                    .on_click(cx.listener(move |this, _, _, cx| this.begin_adopt(id.clone(), cx))),
                            );
                        }
                        section = section
                            .child(faint("project-manager-adopt-note", "The chat keeps its transcript and receives the Manager's instructions on its next turn.".into()))
                            .child(choices);
                    }
                }
                Some(holder) => {
                    // Not while a hand-off runs, nor after one was sent for this holder
                    // and the snapshot still shows it: a second one would target a
                    // chat that is already being replaced.
                    let sent = this.manager.handed_off.as_deref() == Some(holder.as_str());
                    if sent || view.state == "Hand-off in progress" {
                        section = section.child(faint("project-manager-hand-off-pending", "A hand-off is under way. This updates when the successor takes over.".into()));
                    } else {
                        let confirming = this.manager.confirming_hand_off.as_deref() == Some(holder.as_str());
                        let (toggle, confirm) = (holder.clone(), holder);
                        let mut row = crate::components::outline_detail_row(theme).child(
                            crate::work_outline::hints::details_button("project-manager-hand-off", if confirming { "Cancel" } else { "Hand Off\u{2026}" }, theme)
                                .debug_selector(|| "project-manager-hand-off".into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let open = this.manager.confirming_hand_off.as_deref() == Some(toggle.as_str());
                                    this.manager.confirming_hand_off = (!open).then(|| toggle.clone());
                                    this.manager.error = None;
                                    cx.notify();
                                })),
                        );
                        if confirming {
                            row = row.child(
                                crate::work_outline::hints::details_button("project-manager-hand-off-confirm", if busy { "Handing off" } else { "Hand off now" }, theme)
                                    .debug_selector(|| "project-manager-hand-off-confirm".into())
                                    .on_click(cx.listener(move |this, _, _, cx| this.begin_hand_off(confirm.clone(), cx))),
                            );
                        }
                        section = section.child(row);
                        if confirming {
                            let title = this.item().map(|item| item.title.clone()).unwrap_or_default();
                            section = section.child(faint(
                                "project-manager-hand-off-summary",
                                format!("A successor starts at once, takes the workers, wakes and status, and is told: {}", hand_off_summary(&title)),
                            ));
                        }
                    }
                }
            }
            if busy {
                section = section.child(faint("project-manager-busy", "Working\u{2026}".into()));
            }
            if let Some(error) = &this.manager.error {
                section = section.child(line("project-manager-error", error.clone()));
            }
            section = section.child(faint("project-manager-history-heading", "Holder history".into()));
            if view.history.is_empty() {
                section = section.child(faint("project-manager-history-empty", "No hand-offs yet.".into()));
            }
            for entry in view.history {
                section = section.child(faint("project-manager-history", entry));
            }
            section.into_any_element()
        }))
    }
}

#[cfg(feature = "snapshot")]
pub(crate) fn preview_snapshot(mut snapshot: WorkOutlineSnapshot) -> WorkOutlineSnapshot {
    use crate::work_outline::store::fixture_ids::LAUNCH;
    if let Some(item) = snapshot.items.iter_mut().find(|item| item.id == LAUNCH) {
        item.is_project = true;
    }
    // The Required actions list would push the Manager section off the sheet.
    snapshot.user_action_requests.clear();
    snapshot.standing_roles = vec![StandingRole {
        id: mast_proto::standing_role_id(StandingRoleKind::Manager, LAUNCH),
        role: StandingRoleKind::Manager,
        scope_item_id: LAUNCH.into(),
        current_chat_id: Some("preview-manager-2".into()),
        chain: vec!["preview-manager-1".into(), "preview-manager-2".into()],
        fallback_chain: vec![
            mast_proto::StandingRoleModel { harness: "codex".into(), model: None },
            mast_proto::StandingRoleModel { harness: "claude-code".into(), model: Some("claude-sonnet-5-5".into()) },
        ],
        state: StandingRoleState::Idle,
        worker_model: None,
        read_only: Some(false),
        disabled_at_ms: None,
    }];
    snapshot
}

/// The preview's chats: the two Managers and one chat that could take a vacant slot.
#[cfg(feature = "snapshot")]
pub(crate) fn preview_chats() -> Vec<OutlineChat> {
    let chat = |id: &str, title: &str, activity: i64| OutlineChat {
        id: id.into(),
        space_id: Some("s1".into()),
        parent_chat_id: None,
        title: title.into(),
        status: mast_proto::ChatIndicator::Idle,
        archived: id == "preview-manager-1",
        stale: false,
        branch: None,
        harness: None,
        pr_number: None,
        visible: true,
        activity,
        launch_role: None,
        tool_failures: None,
    };
    vec![chat("preview-manager-1", "Release Manager (earlier)", 1), chat("preview-manager-2", "Release Manager", 3), chat("preview-spare", "Spec cleanup", 2)]
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Show Hand Off already asking for confirmation.
    pub(crate) fn set_preview_manager(&mut self) {
        self.manager.confirming_hand_off = Some("preview-manager-2".into());
    }
}

#[cfg(test)]
#[path = "details_manager_tests.rs"]
mod tests;
