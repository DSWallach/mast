//! Continue work in a fresh chat.
use super::*;
use super::work_outline_ui::WorkOutlineModal;
use crate::work_outline::actions::OperationSlot;
use crate::pickers::Pickers;

/// A live worker of the chat handing off: its reports follow the successor.
#[derive(Clone, Debug)]
pub(super) struct HandOffWorker {
    pub(super) title: String,
    pub(super) status: Option<mast_proto::SessionStatus>,
    /// `None` while the outline isn't loaded.
    pub(super) requests: Option<usize>,
}

impl HandOffWorker {
    /// `None` when the worker has no live status yet: the row then shows only its title.
    fn status_word(&self) -> Option<&'static str> {
        Some(match self.status? {
            mast_proto::SessionStatus::Idle => "Idle",
            mast_proto::SessionStatus::Working => "Working",
            mast_proto::SessionStatus::AwaitingInput => "Awaiting input",
            mast_proto::SessionStatus::Errored => "Errored",
        })
    }

    /// One line: title, status and open requests.
    #[cfg(test)]
    pub(super) fn label(&self) -> String {
        let requests = self
            .requests
            .map(|count| format!("{count} open requests"))
            .unwrap_or_else(|| "Request count unavailable".into());
        let status = self.status_word().unwrap_or("No status");
        format!("{} \u{b7} {status} \u{b7} {requests}", self.title)
    }
}

/// The chat's live workers, with their open requests when the outline is loaded.
fn live_workers(
    state: &crate::state::AppState,
    snapshot: Option<&mast_proto::WorkOutlineSnapshot>,
    chat_id: &str,
) -> Vec<HandOffWorker> {
    state
        .chats
        .iter()
        .filter(|worker| !worker.archived && worker.parent_chat_id.as_deref() == Some(chat_id))
        .map(|worker| HandOffWorker {
            title: worker.title.clone().unwrap_or_else(|| "Untitled".into()),
            status: state
                .sessions
                .iter()
                .find(|session| session.chat_id == worker.id)
                .map(|session| session.status),
            requests: snapshot.map(|snapshot| {
                snapshot
                    .user_action_requests
                    .iter()
                    .filter(|request| request.chat_id == worker.id && request.is_unresolved() && !request.deduped)
                    .count()
            }),
        })
        .collect()
}

/// The header chip: the item and role the chat holds ("API Manager"), or its title.
fn source_label(
    chat: &mast_proto::Chat,
    snapshot: Option<&mast_proto::WorkOutlineSnapshot>,
    item: Option<&mast_proto::WorkItemView>,
) -> String {
    let role = snapshot.zip(item).and_then(|(snapshot, item)| snapshot.standing_role_kind_of_chat(&chat.id, &item.id));
    match (role, item) {
        (Some(role), Some(item)) => format!(
            "{} {}",
            item.title,
            match role {
                mast_proto::StandingRoleKind::Manager => "Manager",
                mast_proto::StandingRoleKind::Assistant | mast_proto::StandingRoleKind::SpaceManager => "Space Manager",
                mast_proto::StandingRoleKind::Lead => "Lead",
                mast_proto::StandingRoleKind::Coordinator => "Coordinator",
                mast_proto::StandingRoleKind::Reviewer => "Reviewer",
                mast_proto::StandingRoleKind::Verifier => "Verifier",
            }
        ),
        _ => chat.title.clone().unwrap_or_else(|| "this chat".into()),
    }
}

pub(super) struct HandOffDialog {
    pub(super) chat_id: String,
    source_label: String,
    input: Entity<ComposerInput>,
    default_summary: String,
    pickers: Entity<Pickers>,
    _picker_observe: Subscription,
    pub(super) workers: Vec<HandOffWorker>,
    details_available: bool,
    archive: bool,
    archive_locked: bool,
    pub(super) submitting: bool,
    pub(super) error: Option<String>,
    operation: OperationSlot,
    /// The project's directive changes since its last approved hand-off.
    pub(super) directives: Option<super::hand_off_directives::DialogDirectives>,
}

impl HandOffDialog {
    pub(super) fn is_submitting(&self) -> bool { self.submitting }
    pub(super) fn input_focus(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl Shell {
    #[cfg(feature = "snapshot")]
    pub(crate) fn fixture_snapshot_hand_off(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, _| {
            let solo = std::env::var("MAST_PREVIEW_HANDOFF_SOLO").is_ok_and(|value| value == "1");
            for chat in &mut state.chats {
                if solo && chat.parent_chat_id.as_deref() == Some("fixture-chat") {
                    chat.parent_chat_id = None;
                } else if !solo && chat.id == "fixture-design" {
                    chat.parent_chat_id = Some("fixture-chat".into());
                }
            }
        });
        self.open_hand_off("fixture-chat".into(), cx);
    }

    pub(super) fn hand_off_pickers(&self) -> Option<Entity<Pickers>> {
        match self.work_outline_modal.as_ref() {
            Some(WorkOutlineModal::HandOff(dialog)) => Some(dialog.pickers.clone()),
            _ => None,
        }
    }

    pub(super) fn can_hand_off(&self, chat_id: &str, cx: &App) -> bool {
        self.state.read(cx).chats.iter().any(|chat| {
            chat.id == chat_id && !chat.archived && !chat.is_standing_role_predecessor()
        })
    }

    /// Live Manager and Lead chats of the chat's Space that it could move under:
    /// not itself and not one of its own descendants. Its present parent is
    /// listed too, marked `current`, so the pop-up can show it greyed.
    pub(super) fn reparent_targets(&self, chat_id: &str, cx: &App) -> Vec<crate::work_outline::move_under::MoveTarget> {
        let state = self.state.read(cx);
        let Some(chat) = state.chats.iter().find(|c| c.id == chat_id) else { return Vec::new() };
        let descends_from_chat = |holder: &str| {
            let mut id = holder.to_owned();
            for _ in 0..=state.chats.len() {
                if id == chat_id { return true; }
                match state.chats.iter().find(|c| c.id == id).and_then(|c| c.parent_chat_id.clone()) {
                    Some(parent) => id = parent,
                    None => return false,
                }
            }
            true
        };
        let mut targets = Vec::new();
        for space in &state.spaces {
            if chat.space_id.as_deref() != Some(space.id.as_str()) { continue; }
            let outline = state.work_outline(&space.id);
            let Some(snapshot) = outline.snapshot() else { continue };
            // A Lead or Manager chat moves only under a Manager.
            let holds_role = snapshot.standing_roles.iter().any(|r| r.current_chat_id.as_deref() == Some(chat_id));
            for role in &snapshot.standing_roles {
                let Some(holder) = role.current_chat_id.as_deref() else { continue };
                if descends_from_chat(holder) { continue; }
                // Only a Manager or a Lead takes children here, never the Assistant.
                if !matches!(role.role, mast_proto::StandingRoleKind::Manager | mast_proto::StandingRoleKind::Lead) { continue; }
                if holds_role && role.role != mast_proto::StandingRoleKind::Manager { continue; }
                if let Some(target) = state.chats.iter().find(|c| c.id == holder && !c.archived) {
                    let title = target.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| holder.to_owned());
                    if !targets.iter().any(|t: &crate::work_outline::move_under::MoveTarget| t.id == holder) {
                        let project = snapshot.items.iter().find(|item| item.id == role.scope_item_id).map(|item| item.title.as_str()).filter(|t| !t.is_empty());
                        let group = match project {
                            Some(project) => format!("{} \u{203a} {project}", space.display_name()),
                            None => space.display_name().to_owned(),
                        };
                        // The present parent stays listed, greyed and not selectable.
                        targets.push(crate::work_outline::move_under::MoveTarget {
                            id: holder.to_owned(),
                            title,
                            group,
                            current: chat.parent_chat_id.as_deref() == Some(holder),
                        });
                    }
                }
            }
        }
        targets
    }

    pub(super) fn reparent_chat(&mut self, chat_id: String, parent: Option<String>, cx: &mut Context<Self>) {
        let task = self.state.read(cx).work_outline_actions().reparent_chat(mast_proto::ReparentChatParams {
            chat_id,
            parent_chat_id: parent,
            operation_id: crate::work_outline::actions::new_operation_id(),
            target_device_id: None,
        });
        cx.spawn(async move |this, cx| {
            // The registry change reaches the chat list through its own watch;
            // a refusal is shown as a notice.
            if let Err(error) = task.await {
                tracing::warn!(error = %error.message, "could not reparent the chat");
                this.update(cx, |this, cx| this.show_notice(format!("Could not move the chat: {}", error.message), None, cx)).ok();
            }
        })
        .detach();
    }

    pub(super) fn open_hand_off(&mut self, chat_id: String, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let Some(chat) = state.chats.iter().find(|chat| chat.id == chat_id && !chat.archived && !chat.is_standing_role_predecessor()) else { return };
        let load = chat.space_id.as_deref().map(|space_id| state.work_outline(space_id));
        let snapshot = load.as_ref().and_then(|load| load.snapshot());
        let item = snapshot.and_then(|snapshot| crate::work_outline::instructions::assigned_chats(snapshot).remove(&chat_id)
            .and_then(|id| snapshot.item(&id)));
        let summary = hand_off_summary(item.map(|item| item.title.as_str()).or(chat.title.as_deref()));
        let details_available = item.is_some();
        let config = chat.config.clone();
        let device = chat.space_id.as_deref().and_then(|id| state.space_row(id)).map(|space| space.device_id.clone());
        let workers = live_workers(state, snapshot.map(|s| &**s), &chat_id);
        let source_label = source_label(chat, snapshot.map(|s| &**s), item);
        let composer_pickers = self.composer.read(cx).pickers().clone();
        let pickers = cx.new(|cx| {
            let mut pickers = Pickers::new_chat_launcher(&composer_pickers, device, cx);
            pickers.seed_hand_off(config.as_ref(), cx);
            pickers
        });
        let picker_observe = cx.observe(&pickers, |_, _, cx| cx.notify());
        let input = cx.new(|cx| {
            let mut input = ComposerInput::new("Summary", cx).with_text_metrics(12.5, 18.0).with_auto_grow();
            input.set_text(summary.clone(), cx);
            input
        });
        if !details_available {
            // Selecting the source makes its Space's outline watch active.
            self.open_chat(chat_id.clone(), cx);
        }
        self.begin_work_outline_modal(WorkOutlineModal::HandOff(HandOffDialog {
            chat_id, source_label, input, default_summary: summary, pickers, _picker_observe: picker_observe, workers, details_available, archive: true, archive_locked: false, submitting: false,
            error: None,
            operation: OperationSlot::default(),
            directives: None,
        }), cx);
        self.start_hand_off_directives(cx);
    }

    pub(super) fn refresh_hand_off_details(&mut self, cx: &mut Context<Self>) {
        let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_ref() else { return };
        if dialog.details_available { return; }
        let chat_id = dialog.chat_id.clone();
        let state = self.state.read(cx);
        let Some(space_id) = state.chats.iter().find(|chat| chat.id == chat_id).and_then(|chat| chat.space_id.as_deref()) else { return };
        let load = state.work_outline(space_id);
        let Some(snapshot) = load.snapshot() else { return };
        let Some(item) = crate::work_outline::instructions::assigned_chats(snapshot).remove(&chat_id).and_then(|id| snapshot.item(&id)) else { return };
        let summary = hand_off_summary(Some(&item.title));
        let workers = live_workers(state, Some(snapshot), &chat_id);
        let label = state.chats.iter().find(|chat| chat.id == chat_id).map(|chat| source_label(chat, Some(snapshot), Some(item)));
        let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_mut() else { return };
        dialog.workers = workers;
        if let Some(label) = label {
            dialog.source_label = label;
        }
        dialog.details_available = true;
        dialog.input.update(cx, |input, cx| {
            if input.text() == dialog.default_summary {
                input.set_text(summary.clone(), cx);
            }
        });
        dialog.default_summary = summary;
        self.start_hand_off_directives(cx);
    }

    pub(super) fn note_local_pin_handoff_edit(&mut self, chat_id: &str) -> bool {
        for intent in &mut self.settings.local_pin_handoffs {
            if intent.cancelled {
                continue;
            }
            if intent.source == chat_id || intent.requested_successor == chat_id {
                intent.cancelled = true;
            } else if !intent.edited_chats.iter().any(|id| id == chat_id) {
                // A resumed hand-off can return a different successor. Save
                // edits until the completion identifies which chat it used.
                intent.edited_chats.push(chat_id.to_owned());
            }
        }
        // Save the pin order even if this edit repeats a cancellation.
        // Otherwise a restart can keep the earlier pin but lose the unpin.
        !self.settings.local_pin_handoffs.is_empty()
    }

    fn record_local_pin_handoff(
        &mut self,
        profile: &str,
        source: &str,
        requested: &str,
        cx: &mut Context<Self>,
    ) -> std::io::Result<()> {
        let intent = settings::LocalPinHandoff {
            source: source.to_owned(),
            requested_successor: requested.to_owned(),
            cancelled: false,
            edited_chats: Vec::new(),
        };
        if self.settings.local_pin_handoffs.iter().any(|item| item.requested_successor == requested) {
            return settings::flush_checked(cx);
        }
        if !self.settings.sidebar_pins(profile).iter().any(|id| id == source)
            || self.state.read(cx).sidebar_preferences.local_handoffs.iter().any(|entry| intent.matches(entry))
        {
            return Ok(());
        }
        self.settings.local_pin_handoffs.push(intent);
        self.schedule_save(cx);
        settings::flush_checked(cx)
    }

    pub(super) fn reconcile_local_pin_handoffs(&mut self, profile: &str, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        if self.local_pin_handoffs_revision == state.sidebar_handoffs_revision {
            return;
        }
        self.local_pin_handoffs_revision = state.sidebar_handoffs_revision;
        let completions = state.sidebar_preferences.local_handoffs.clone();
        let mut changed = false;
        for completion in completions {
            if completion.automatic {
                let key = format!("{}>{}", completion.source, completion.successor);
                if !self.settings.applied_automatic_handoffs.insert(key) {
                    continue;
                }
                // Consume even a no-op so a later pin edit wins.
                changed = true;
            }
            if self.complete_local_pin_handoff(profile, &completion, cx) {
                changed = true;
            } else if completion.automatic {
                self.transfer_local_pin(profile, &completion, cx);
            }
        }
        if changed {
            self.save_local_pin_handoffs(cx);
        }
    }

    /// Remove the predecessor's pin. A newly pinned successor takes its place.
    fn transfer_local_pin(
        &mut self,
        profile: &str,
        completion: &mast_proto::CompletedSidebarHandoff,
        cx: &App,
    ) {
        let Some(pins) = self
            .settings
            .sidebar_pinned_session_ids_by_profile
            .get_mut(profile)
        else {
            return;
        };
        let Some(position) = pins.iter().position(|pin| *pin == completion.source) else {
            return;
        };
        if pins.contains(&completion.successor) {
            pins.remove(position);
            return;
        }
        pins[position] = completion.successor.clone();
        // The completion can reach the shell before the chat watch.
        if !self
            .state
            .read(cx)
            .chats
            .iter()
            .any(|chat| chat.id == completion.successor)
        {
            self.unobserved_local_handoff_pins
                .insert(completion.successor.clone());
        }
    }

    fn complete_local_pin_handoff(
        &mut self,
        profile: &str,
        completion: &mast_proto::CompletedSidebarHandoff,
        cx: &App,
    ) -> bool {
        let mut matching = self
            .settings
            .local_pin_handoffs
            .iter()
            .filter(|intent| intent.matches(completion));
        let Some(first) = matching.next() else {
            return false;
        };
        let unchanged = |intent: &settings::LocalPinHandoff| {
            !intent.cancelled && !intent.edited_chats.contains(&completion.successor)
        };
        let transfer = unchanged(first) && matching.all(unchanged);
        self.settings
            .local_pin_handoffs
            .retain(|intent| !intent.matches(completion));
        if transfer {
            self.transfer_local_pin(profile, completion, cx);
        }
        true
    }

    fn save_local_pin_handoffs(&mut self, cx: &mut Context<Self>) {
        // Publish the pin order and receipts together, after the whole batch.
        // A restart either replays the old snapshot or loads the new pair.
        self.schedule_save(cx);
        settings::flush(cx);
    }

    /// The chat `source` was handed off to, if the chat list has one: the
    /// chat whose recorded hand-off came from `source` (a live one first, then
    /// the latest made).
    pub(super) fn hand_off_successor(&self, source: &str, cx: &App) -> Option<String> {
        self.state.read(cx).chats.iter()
            .filter(|chat| chat.hand_off_from.as_deref() == Some(source))
            .max_by_key(|chat| (!chat.archived, chat.created_at))
            .map(|chat| chat.id.clone())
    }

    /// The hand-off is done: close the dialog, carry the sidebar pin over,
    /// open the successor and say so.
    fn finish_hand_off(&mut self, source: String, successor: String, requested: String, local_pin_profile: Option<&str>, unreviewed: usize, cx: &mut Context<Self>) {
        self.work_outline_modal = None;
        self.work_outline_modal_focus_pending = false;
        self.work_outline_prior_focus = None;
        if let Some(profile) = local_pin_profile
            && self.complete_local_pin_handoff(
                profile,
                &mast_proto::CompletedSidebarHandoff {
                    source,
                    successor: successor.clone(),
                    retry_chat_ids: vec![requested],
                    automatic: false,
                },
                cx,
            )
        {
            self.save_local_pin_handoffs(cx);
        }
        self.state.update(cx, |state, cx| {
            state.refresh_admin_grants(cx);
            state.refresh_personal_assistant(cx);
        });
        let notice = if unreviewed > 0 {
            format!("Handed off to a new chat. {}", super::hand_off_directives::unreviewed_text(unreviewed))
        } else {
            "Handed off to a new chat".to_owned()
        };
        self.show_notice(notice, Some(("Open".into(), successor.clone())), cx);
        self.open_chat(successor, cx);
    }

    pub(super) fn submit_hand_off(&mut self, cx: &mut Context<Self>) {
        let actions = self.state.read(cx).work_outline_actions();
        let local_pin_profile = (self.state.read(cx).workspace_scope == Some(WorkspaceScope::Local))
            .then(|| self.active_sidebar_pin_profile_key(cx))
            .flatten();
        let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_mut() else { return };
        if dialog.submitting { return; }
        let summary = dialog.input.read(cx).text().trim().to_owned();
        if summary.is_empty() { dialog.error = Some("Enter a summary".into()); cx.notify(); return; }
        let source = dialog.chat_id.clone();
        let choice = dialog.pickers.read(cx).resolved(cx);
        let harness = choice.harness;
        let model = choice.model;
        let reasoning = choice.reasoning;
        let model_options = choice.model_options;
        let archive = dialog.archive;
        let operation_id = dialog.operation.id_for(&format!(
            "{summary}|{harness:?}|{model:?}|{reasoning:?}|{model_options:?}|{archive}"
        ));
        let requested = mast_proto::derive_id(&operation_id, mast_proto::roles::CHAT);
        if let Some(profile) = local_pin_profile.as_deref()
            && let Err(err) = self.record_local_pin_handoff(profile, &source, &requested, cx)
        {
            if let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_mut() {
                dialog.error = Some(format!("Could not save the hand-off pin: {err}"));
            }
            cx.notify();
            return;
        }
        let params = mast_proto::HandOffOrchestratorParams {
            chat_id: source.clone(),
            summary,
            operation_id,
            archive: Some(archive),
            harness,
            model,
            reasoning,
            model_options,
        };
        let review = match self.work_outline_modal.as_ref() {
            Some(WorkOutlineModal::HandOff(dialog)) => super::hand_off_directives::plan(dialog.directives.as_ref(), cx),
            _ => None,
        };
        let step = match review {
            None => super::hand_off_directives::Step::Direct(actions.hand_off_orchestrator(params)),
            Some(plan) => super::hand_off_directives::Step::AfterReview(Box::new((plan, params, actions))),
        };
        let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_mut() else {
            return;
        };
        dialog.archive_locked = true;
        dialog.submitting = true;
        dialog.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (result, unreviewed) = step.run(&this, cx).await;
            this.update(cx, |this, cx| {
                let Some(WorkOutlineModal::HandOff(dialog)) = this.work_outline_modal.as_mut() else { return };
                if dialog.chat_id != source { return; }
                dialog.submitting = false;
                match result {
                    Ok(reply) if reply.state != mast_proto::WorkItemLaunchState::Rejected => {
                        this.finish_hand_off(source, reply.chat_id, requested, local_pin_profile.as_deref(), unreviewed, cx);
                    }
                    Ok(reply) => { dialog.error = Some(reply.detail.unwrap_or_else(|| "The host rejected the first turn".into())); cx.notify(); }
                    // A reply lost on the way can leave the successor made: if the chat
                    // the operation derives is already here, the hand-off happened.
                    Err(_) if this.state.read(cx).chats.iter().any(|chat| chat.id == requested) => {
                        this.finish_hand_off(source, requested.clone(), requested, local_pin_profile.as_deref(), unreviewed, cx);
                    }
                    Err(error) => { dialog.error = Some(error.message); cx.notify(); }
                }
            }).ok();
        }).detach();
    }
}

fn hand_off_summary(title: Option<&str>) -> String {
    format!("Continue {}. Read the source chat and work item for context, instructions, and any active workers.", title.unwrap_or("this work"))
}

/// The source chat's context use as a whole percent, when it is the selected
/// chat (the only one whose usage the UI holds).
fn context_percent(shell: &Shell, chat_id: &str, cx: &Context<Shell>) -> Option<u32> {
    let state = shell.state.read(cx);
    if state.selected_chat.as_deref() != Some(chat_id) {
        return None;
    }
    crate::context_usage::limited_usage(state)
        .and_then(mast_proto::ContextUsage::fraction)
        .map(|fraction| (fraction * 100.0).round().clamp(0.0, 999.0) as u32)
}

fn worker_dot(theme: &Theme, worker: &HandOffWorker) -> gpui::Hsla {
    match worker.status {
        Some(mast_proto::SessionStatus::Working) => theme.accent,
        Some(mast_proto::SessionStatus::AwaitingInput) => theme.warning,
        Some(mast_proto::SessionStatus::Errored) => theme.danger,
        _ => theme.text_faint,
    }
}

pub(super) fn hand_off_card(
    dialog: &HandOffDialog,
    shell: &Shell,
    viewport: gpui::Size<gpui::Pixels>,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    use crate::components::dialog_parts as parts;
    let (viewport_width, viewport_height) = (f32::from(viewport.width), f32::from(viewport.height));
    let directive_block = super::hand_off_directives::block(dialog.directives.as_ref(), dialog.submitting, theme, cx);
    let context = context_percent(shell, &dialog.chat_id, cx);
    // The role chip stays neutral: role colours belong to the outline rows (D-68).
    let header = parts::dialog_header(theme, "Hand off")
        .child(parts::dialog_header_chip(theme, dialog.source_label.clone(), false).debug_selector(|| "hand-off-source".into()))
        .child(div().flex_1())
        .children(context.map(|percent| {
            let color = if percent >= 80 { theme.warning } else { theme.text_muted };
            parts::dialog_tag(theme, format!("ctx {percent}%"), color).debug_selector(|| "hand-off-context".into())
        }));

    let mut body = parts::dialog_body_band(theme, "hand-off-body")
        .debug_selector(|| "hand-off-body".into())
        .children(crate::components::explainer(&crate::guided_help::HAND_OFF, theme, cx))
        .children(directive_block);
    if !dialog.workers.is_empty() {
        let mut list = div().flex().flex_col();
        for (index, worker) in dialog.workers.iter().enumerate() {
            let tag = worker.requests.filter(|count| *count > 0).map(|count| {
                parts::dialog_tag(theme, if count == 1 { "1 open request".to_string() } else { format!("{count} open requests") }, theme.warning).ml(px(4.0))
            });
            // The status is spelled out in every layout so the dot's colour is never the only cue.
            let title = match worker.status_word() {
                Some(status) => format!("{} \u{b7} {status}", worker.title),
                None => worker.title.clone(),
            };
            list = list.child(parts::dialog_worker_row(theme, index, worker_dot(theme, worker), title, tag));
        }
        body = body.child(
            parts::dialog_field_block(theme)
                .child(parts::dialog_label(theme, parts::label_for(theme, "Workers that move with it", "Workers"), None))
                .child(div().id("hand-off-workers").debug_selector(|| "hand-off-workers".into()).max_h(px(180.0)).overflow_y_scroll().child(list)),
        );
    }
    body = body
        .child(
            parts::dialog_field_block(theme)
                .child(parts::dialog_label(theme, "Summary for the successor", None))
                .child(parts::dialog_textarea(theme, dialog.input.clone().into_any_element(), 64.0)),
        )
        .child(
            parts::dialog_check(theme, "hand-off-archive", dialog.archive, "Archive this chat")
                .debug_selector(|| "hand-off-archive".into())
                .when(dialog.archive_locked, |row| row.cursor_default())
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(WorkOutlineModal::HandOff(dialog)) = this.work_outline_modal.as_mut()
                        && !dialog.archive_locked
                    {
                        dialog.archive = !dialog.archive;
                        cx.notify();
                    }
                })),
        )
        .when(dialog.archive_locked && !dialog.submitting && dialog.error.is_some(), |body| {
            body.child(div().mt(px(4.0)).text_color(theme.text_muted).child("Retry uses the original archive choice."))
        })
        .when_some(dialog.error.clone(), |body, error| body.child(div().mt(px(8.0)).text_color(theme.warning).child(SharedString::from(error))));

    let footer = parts::dialog_footer(theme)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(parts::dialog_footer_meta(theme, "Successor:").flex_none())
                .child(dialog.pickers.clone()),
        )
        .child(div().flex_1())
        .child(
            popover::btn_ghost(theme, "Cancel", "hand-off-cancel")
                .id("hand-off-cancel")
                .debug_selector(|| "hand-off-cancel".into())
                .flex()
                .items_center()
                .children(parts::dialog_key(theme, "escape"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.cancel_work_outline_modal(window, cx);
                })),
        )
        .child(
            popover::btn_primary(theme, if dialog.submitting { "Handing off\u{2026}" } else { "Hand off" })
                .id("hand-off-submit")
                .debug_selector(|| "hand-off-submit".into())
                .on_click(cx.listener(|this, _, _, cx| this.submit_hand_off(cx))),
        );

    parts::dialog_frame(theme, parts::DialogWidth::Small, viewport_width)
        .max_h(px((viewport_height - 32.0).max(160.0)))
        .flex()
        .flex_col()
        .debug_selector(|| "hand-off-dialog".into())
        .child(header)
        .child(body)
        .child(footer)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::store::fixture_ids::{CHAT_API, CHAT_UI};
    use std::sync::{Arc, Mutex};

    #[gpui::test]
    fn solo_chat_can_hand_off_without_loaded_item_details(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(
            move |method, params| {
                recorded.lock().unwrap().push((method.to_owned(), params));
                Err(mast_rpc::RpcError::Failed("host unavailable".into()))
            },
        ));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.set_work_outline_for_test(mast_proto::WorkOutlineSnapshot::unavailable(
                    "s1", false, 0,
                ));
                state.work_outline_actions_override = Some(actions);
            });
            assert!(shell.can_hand_off(CHAT_API, cx));
            shell.open_hand_off(CHAT_API.into(), cx);
            let Some(WorkOutlineModal::HandOff(dialog)) = &shell.work_outline_modal else {
                panic!()
            };
            assert!(dialog.workers.is_empty());
            assert!(!dialog.details_available);
            assert!(dialog.error.is_none());
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.lock().unwrap().len(), 1);
        shell.update(cx, |shell, cx| {
            shell.work_outline_modal = None;
            shell.state.update(cx, |state, _| {
                state
                    .chats
                    .iter_mut()
                    .find(|chat| chat.id == CHAT_API)
                    .unwrap()
                    .archived = true;
            });
            assert!(!shell.can_hand_off(CHAT_API, cx));
            shell.open_hand_off(CHAT_API.into(), cx);
            assert!(shell.work_outline_modal.is_none());
        });
    }

    #[gpui::test]
    fn dialog_lists_live_workers_and_prefills_summary(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            assert!(shell.can_hand_off(CHAT_API, cx));
            shell.state.update(cx, |state, _| {
                let worker = state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap();
                worker.parent_chat_id = Some(CHAT_API.into());
            });
            assert!(shell.can_hand_off(CHAT_API, cx));
            shell.open_hand_off(CHAT_API.into(), cx);
            let Some(WorkOutlineModal::HandOff(dialog)) = &shell.work_outline_modal else { panic!("hand-off dialog not opened") };
            assert!(dialog.input.read(cx).text().starts_with("Continue "));
            assert!(dialog.input.read(cx).text().ends_with("Read the source chat and work item for context, instructions, and any active workers."));
            assert_eq!(dialog.workers.len(), 1);
            assert!(dialog.workers[0].label().contains("Title of"));
            assert!(dialog.workers[0].label().contains("0 open requests"));
            assert!(dialog.archive);
        });
    }

    #[gpui::test]
    fn dialog_refreshes_after_outline_arrives(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().parent_chat_id = Some(CHAT_API.into());
                state.set_work_outline_for_test(mast_proto::WorkOutlineSnapshot::unavailable("s1", false, 0));
            });
            shell.open_hand_off(CHAT_API.into(), cx);
            let Some(WorkOutlineModal::HandOff(dialog)) = &shell.work_outline_modal else { panic!() };
            assert!(!dialog.details_available);
            shell.state.update(cx, |state, _| state.set_work_outline_for_test(crate::work_outline::store::fixture_snapshot("s1")));
            shell.refresh_hand_off_details(cx);
            let Some(WorkOutlineModal::HandOff(dialog)) = &shell.work_outline_modal else { panic!() };
            assert!(dialog.details_available);
            assert!(dialog.error.is_none());
            assert!(dialog.workers[0].label().contains("0 open requests"));
        });
    }

    #[gpui::test]
    fn hand_off_submit_sends_summary_and_default_archive_choice(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(move |method, params| {
            recorded.lock().unwrap().push((method.to_owned(), params));
            Ok(serde_json::json!({"chatId":"successor", "messageId":"m", "commandId":"c", "executionRoot":"/work", "state":"queued"}))
        }));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().parent_chat_id = Some(CHAT_API.into());
                state.chats.iter_mut().find(|chat| chat.id == CHAT_API).unwrap().config = Some(mast_proto::ChatConfig { approval_rules: false,
                    harness: mast_proto::HarnessId::Codex, model: Some("source-model".into()), reasoning: None,
                    model_options: Default::default(), sandbox: mast_proto::SandboxLevel::WorkspaceWrite, auto_approve: false,
                });
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.work_outline_actions_override = Some(actions);
            });
            let profile = shell.active_sidebar_pin_profile_key(cx).unwrap();
            *shell.settings.sidebar_pins_mut(profile) = vec![CHAT_API.into(), CHAT_UI.into()];
            shell.open_hand_off(CHAT_API.into(), cx);
            let Some(WorkOutlineModal::HandOff(dialog)) = shell.work_outline_modal.as_mut() else { panic!() };
            dialog.pickers.update(cx, |pickers, cx| {
                let selected = pickers.resolved(cx);
                assert_eq!(selected.harness, Some(mast_proto::HarnessId::Codex));
                assert_eq!(selected.model.as_deref(), Some("source-model"));
                pickers.pick_harness(mast_proto::HarnessId::ClaudeCode, cx);
                pickers.pick_model_for_tests("claude-opus-5-5", cx);
                let opus: Vec<mast_proto::Model> = serde_json::from_value(serde_json::json!([{
                    "id":"claude-opus-5-5","label":"Opus 5.5","reasoningLevels":["high"],
                    "options":[{"id":"contextWindow","label":"Context Window","defaultChoice":"default","choices":[
                        {"id":"default","label":"Default"},{"id":"500k","label":"500K"},{"id":"1m","label":"1M"}]}]
                }])).unwrap();
                pickers.apply_model_catalog(mast_proto::HarnessId::ClaudeCode, crate::popover::Loadable::Ready(opus), cx);
                pickers.pick_option_for_tests("contextWindow", "500k", cx);
            });
            dialog.input.update(cx, |input, cx| input.set_text("Continue coordinating", cx));
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, mast_rpc::methods::HAND_OFF_ORCHESTRATOR);
        assert_eq!(calls[0].1["chatId"], CHAT_API);
        assert_eq!(calls[0].1["summary"], "Continue coordinating");
        assert_eq!(calls[0].1["archive"], true);
        assert_eq!(calls[0].1["harness"], "claude-code");
        assert_eq!(calls[0].1["model"], "claude-opus-5-5");
        // The window picked with the new harness rides the request.
        assert_eq!(calls[0].1["modelOptions"]["contextWindow"], "500k");
        assert!(calls[0].1["operationId"].as_str().is_some());
        shell.update(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none());
            // A success before the watch sees the successor must survive pin cleanup.
            shell.state.update(cx, |state, _| state.chats_synced = true);
            shell.reconcile_sidebar_pins(cx);
            let profile = shell.active_sidebar_pin_profile_key(cx).unwrap();
            assert_eq!(
                shell.settings.sidebar_pins(&profile),
                ["successor", CHAT_UI]
            );
            assert!(
                !shell
                    .mutations
                    .iter()
                    .any(|mutation| mutation["op"] == "setChatArchived")
            );
        });
    }

    #[gpui::test]
    fn hand_off_sends_unchecked_archive_choice(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(
            move |_, params| {
                recorded.lock().unwrap().push(params);
                Ok(
                    serde_json::json!({"chatId":"successor", "messageId":"m", "commandId":"c",
                    "executionRoot":"/work", "state":"queued"}),
                )
            },
        ));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.work_outline_actions_override = Some(actions)
            });
            shell.open_hand_off(CHAT_API.into(), cx);
        });
        super::super::chat_item_tests::draw(cx);
        let archive = cx.debug_bounds("hand-off-archive").unwrap().center();
        cx.simulate_click(archive, gpui::Modifiers::default());
        shell.update(cx, |shell, cx| shell.submit_hand_off(cx));
        cx.run_until_parked();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["archive"], false);
    }

    #[gpui::test]
    fn hand_off_retry_keeps_the_archive_choice_after_a_lost_reply(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(
            move |_, params| {
                let mut recorded = recorded.lock().unwrap();
                recorded.push(params);
                if recorded.len() <= crate::work_outline::actions::MAX_ATTEMPTS as usize {
                    Err(mast_rpc::RpcError::Transport("reply lost".into()))
                } else {
                    Ok(
                        serde_json::json!({"chatId":"successor", "messageId":"m", "commandId":"c",
                    "executionRoot":"/work", "state":"queued"}),
                    )
                }
            },
        ));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.work_outline_actions_override = Some(actions)
            });
            shell.open_hand_off(CHAT_API.into(), cx);
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        super::super::chat_item_tests::draw(cx);
        let archive = cx.debug_bounds("hand-off-archive").unwrap().center();
        cx.simulate_click(archive, gpui::Modifiers::default());
        shell.update(cx, |shell, cx| shell.submit_hand_off(cx));
        cx.run_until_parked();
        let calls = calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            crate::work_outline::actions::MAX_ATTEMPTS as usize + 1
        );
        assert_eq!(calls[0]["archive"], true);
        assert!(calls.iter().all(|request| request == &calls[0]));
        shell.read_with(cx, |shell, _| assert!(shell.work_outline_modal.is_none()));
    }

    fn publish_completions(state: &mut AppState, handoffs: Vec<mast_proto::CompletedSidebarHandoff>) {
        let mut preferences = state.sidebar_preferences.clone();
        preferences.local_handoffs = handoffs;
        state.apply_sidebar_preferences(preferences);
    }

    fn automatic_completion(source: &str, successor: &str) -> mast_proto::CompletedSidebarHandoff {
        mast_proto::CompletedSidebarHandoff {
            source: source.into(),
            successor: successor.into(),
            retry_chat_ids: Vec::new(),
            automatic: true,
        }
    }

    #[gpui::test]
    fn automatic_handoff_replays_after_restart_and_saves_pin_with_receipt(
        cx: &mut gpui::TestAppContext,
    ) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let (boot, chats) = shell.update(cx, |shell, cx| {
            *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
            shell.schedule_save(cx);
            settings::flush(cx);
            (shell.boot.clone(), shell.state.read(cx).chats.clone())
        });

        // The host completed the hand-off while the old settings were still on disk.
        let saved = settings::UiSettings::load(&boot.data_dir);
        assert_eq!(saved.sidebar_pins("local"), [CHAT_API]);
        assert!(saved.applied_automatic_handoffs.is_empty());
        cx.update(|_, cx| {
            settings::init(saved, boot.data_dir.as_path(), cx);
            let state = cx.new(|_| AppState::new());
            state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.chats = chats;
                publish_completions(state, vec![automatic_completion(CHAT_API, CHAT_UI)]);
            });
            let restarted = cx.new(|cx| Shell::new(state, boot.clone(), cx));
            restarted.update(cx, |shell, cx| shell.reconcile_sidebar_pins(cx));

            // Read disk immediately, before the settings debounce can fire.
            let saved = settings::UiSettings::load(&boot.data_dir);
            assert_eq!(saved.sidebar_pins("local"), [CHAT_UI]);
            assert!(
                saved.applied_automatic_handoffs.contains(&format!("{CHAT_API}>{CHAT_UI}"))
            );
        });
    }

    #[gpui::test]
    fn automatic_handoff_batch_moves_the_local_pin_to_the_end_of_the_chain(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::store::fixture_ids::CHAT_LOOSE_A;

        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
            shell.state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                // The registry emits predecessors before their successors.
                publish_completions(state, vec![
                    automatic_completion(CHAT_API, CHAT_UI),
                    automatic_completion(CHAT_UI, CHAT_LOOSE_A),
                ]);
            });
            shell.reconcile_sidebar_pins(cx);
            let saved = settings::UiSettings::load(&shell.boot.data_dir);
            assert_eq!(saved.sidebar_pins("local"), [CHAT_LOOSE_A]);
            assert_eq!(saved.applied_automatic_handoffs.len(), 2);
        });
    }

    #[gpui::test]
    fn automatic_handoff_history_remains_inert_past_200_receipts(
        cx: &mut gpui::TestAppContext,
    ) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
            let first = automatic_completion(CHAT_API, CHAT_UI);
            shell.state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                publish_completions(state, vec![first]);
            });
            shell.reconcile_sidebar_pins(cx);
            assert_eq!(shell.settings.sidebar_pins("local"), [CHAT_UI]);

            // The user later unpins the successor and re-pins the old chat.
            *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
            shell.state.update(cx, |state, _| {
                let mut handoffs = state.sidebar_preferences.local_handoffs.clone();
                handoffs.extend((0..200).map(|i| {
                    automatic_completion(&format!("source-{i}"), &format!("successor-{i}"))
                }));
                publish_completions(state, handoffs);
            });
            shell.reconcile_sidebar_pins(cx);

            shell.settings = settings::UiSettings::load(&shell.boot.data_dir);
            assert_eq!(shell.settings.applied_automatic_handoffs.len(), 201);
            // Replay the full history as a freshly attached shell would.
            shell.local_pin_handoffs_revision = 0;
            shell.reconcile_sidebar_pins(cx);
            assert_eq!(shell.settings.sidebar_pins("local"), [CHAT_API]);
        });
    }

    #[gpui::test]
    fn agent_handoff_moves_the_local_pin_once(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                publish_completions(state, vec![automatic_completion(CHAT_API, CHAT_UI)]);
            });
            *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
            shell.reconcile_sidebar_pins(cx);
            assert_eq!(shell.settings.sidebar_pins("local"), [CHAT_UI]);
            // The user re-pins the old chat and unpins the new one: the
            // replayed completion stays inert.
            *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
            shell.local_pin_handoffs_revision = 0;
            shell.reconcile_sidebar_pins(cx);
            assert_eq!(shell.settings.sidebar_pins("local"), [CHAT_API]);
        });
    }

    #[gpui::test]
    fn automatic_handoff_removes_source_when_successor_is_already_pinned(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::store::fixture_ids::CHAT_LOOSE_A;

        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            *shell.settings.sidebar_pins_mut("local".into()) =
                vec![CHAT_API.into(), CHAT_LOOSE_A.into(), CHAT_UI.into()];
            shell.state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                publish_completions(state, vec![automatic_completion(CHAT_API, CHAT_UI)]);
            });
            shell.reconcile_sidebar_pins(cx);
            let saved = settings::UiSettings::load(&shell.boot.data_dir);
            assert_eq!(saved.sidebar_pins("local"), [CHAT_LOOSE_A, CHAT_UI]);
        });
    }

    #[gpui::test]
    fn local_handoff_pin_recovers_from_disk_without_the_dialog_callback(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::work_outline::store::fixture_ids::CHAT_LOOSE_A;
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let actions =
            crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(|_, _| {
                Err(mast_rpc::RpcError::Transport("reply lost".into()))
            }));
        let (boot, chats) = shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.work_outline_actions_override = Some(actions);
            });
            *shell.settings.sidebar_pins_mut("local".into()) =
                vec![CHAT_LOOSE_A.into(), CHAT_API.into(), CHAT_UI.into()];
            shell.open_hand_off(CHAT_API.into(), cx);
            shell.submit_hand_off(cx);
            (shell.boot.clone(), shell.state.read(cx).chats.clone())
        });
        cx.run_until_parked();
        let saved = settings::UiSettings::load(&boot.data_dir);
        assert_eq!(saved.local_pin_handoffs.len(), 1);
        let intent = saved.local_pin_handoffs[0].clone();
        let completion = mast_proto::CompletedSidebarHandoff {
            source: CHAT_API.into(),
            successor: "successor".into(),
            retry_chat_ids: vec![intent.requested_successor],
            automatic: false,
        };
        cx.update(|_, cx| {
            settings::init(saved, boot.data_dir.as_path(), cx);
            let state = cx.new(|_| AppState::new());
            state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.chats = chats;
                publish_completions(state, vec![completion]);
            });
            let restarted = cx.new(|cx| Shell::new(state, boot.clone(), cx));
            restarted.update(cx, |shell, cx| {
                assert!(shell.work_outline_modal.is_none());
                shell.reconcile_sidebar_pins(cx);
                assert_eq!(
                    shell.settings.sidebar_pins("local"),
                    [CHAT_LOOSE_A, "successor", CHAT_UI]
                );
                // A user can unpin the successor and pin the original chat
                // after observing the transfer. Replaying the watch is inert.
                *shell.settings.sidebar_pins_mut("local".into()) =
                    vec![CHAT_API.into(), CHAT_UI.into()];
                shell.schedule_save(cx);
                settings::flush(cx);
                shell.reconcile_sidebar_pins(cx);
                let saved_again = settings::UiSettings::load(&boot.data_dir);
                assert_eq!(saved_again.sidebar_pins("local"), [CHAT_API, CHAT_UI]);
                assert!(saved_again.local_pin_handoffs.is_empty());
            });
        });
    }

    #[gpui::test]
    fn local_handoff_pin_preserves_successor_unpin_across_settings_reload(
        cx: &mut gpui::TestAppContext,
    ) {
        use mast_proto::SidebarPinChange;

        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.workspace_scope = Some(WorkspaceScope::Local)
            });
            for requested in [CHAT_UI, "fresh-request"] {
                shell.state.update(cx, |state, _| {
                    publish_completions(state, Vec::new());
                });
                *shell.settings.sidebar_pins_mut("local".into()) = vec![CHAT_API.into()];
                shell
                    .record_local_pin_handoff("local", CHAT_API, requested, cx)
                    .unwrap();
                assert!(shell.apply_sidebar_pin_change(
                    "local".into(),
                    SidebarPinChange::Pin {
                        session_id: CHAT_UI.into(),
                        after: None,
                        before: None,
                    },
                    cx
                ));
                assert!(shell.apply_sidebar_pin_change(
                    "local".into(),
                    SidebarPinChange::Unpin {
                        session_id: CHAT_UI.into(),
                    },
                    cx
                ));

                let data_dir = shell.boot.data_dir.clone();
                shell.settings = settings::UiSettings::load(&data_dir);
                assert_eq!(shell.settings.local_pin_handoffs.len(), 1);
                assert_eq!(shell.settings.sidebar_pins("local"), [CHAT_API]);
                shell.state.update(cx, |state, _| {
                    publish_completions(state, vec![mast_proto::CompletedSidebarHandoff {
                            source: CHAT_API.into(),
                            successor: CHAT_UI.into(),
                            retry_chat_ids: if requested == CHAT_UI {
                                Vec::new()
                            } else {
                                vec![requested.into()]
                            },
                            automatic: false,
                        }]);
                });
                shell.reconcile_sidebar_pins(cx);
                shell.reconcile_sidebar_pins(cx);
                let saved = settings::UiSettings::load(&data_dir);
                assert_eq!(
                    saved.sidebar_pins("local"),
                    [CHAT_API],
                    "pin edit survived completion of {requested}"
                );
                assert!(saved.local_pin_handoffs.is_empty());
            }
        });
    }

    #[gpui::test]
    fn submit_error_keeps_dialog_open(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(|_, _| Err(mast_rpc::RpcError::Failed("transfer failed".into()))));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().parent_chat_id = Some(CHAT_API.into());
                state.work_outline_actions_override = Some(actions);
            });
            shell.open_hand_off(CHAT_API.into(), cx);
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::HandOff(dialog)) = &shell.work_outline_modal else { panic!() };
            assert!(dialog.error.as_deref().unwrap().contains("transfer failed"));
            assert!(!dialog.submitting);
        });
    }

    fn successor_reply(chat: &str) -> serde_json::Value {
        serde_json::json!({"chatId": chat, "messageId":"m", "commandId":"c", "executionRoot":"/work", "state":"queued"})
    }

    #[gpui::test]
    fn an_archived_chat_finds_the_successor_its_hand_off_made(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            assert_eq!(shell.hand_off_successor(CHAT_API, cx), None);
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_API).unwrap().archived = true;
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().hand_off_from = Some(CHAT_API.into());
            });
            assert_eq!(shell.hand_off_successor(CHAT_API, cx).as_deref(), Some(CHAT_UI));
            // A chat nothing was handed off from, and the successor itself, have none.
            assert_eq!(shell.hand_off_successor(CHAT_UI, cx), None);
        });
    }

    #[gpui::test]
    fn a_live_successor_can_hand_off_again(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_API).unwrap().archived = true;
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().hand_off_from = Some(CHAT_API.into());
            });
            assert!(!shell.can_hand_off(CHAT_API, cx), "the archived source cannot");
            assert!(shell.can_hand_off(CHAT_UI, cx), "its live successor can");
            shell.open_hand_off(CHAT_UI.into(), cx);
            assert!(matches!(shell.work_outline_modal, Some(WorkOutlineModal::HandOff(_))));
        });
    }

    #[gpui::test]
    fn the_outline_chat_menu_offers_open_successor_only_on_an_archived_hand_off_source(cx: &mut gpui::TestAppContext) {
        use crate::work_outline::outline_view::context_menu::{MenuAction, MenuKind, OutlineContextMenu};
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let entry = |shell: &gpui::Entity<Shell>, cx: &mut gpui::VisualTestContext, kind: MenuKind| {
            shell.read_with(cx, |shell, cx| {
                let mut menu = OutlineContextMenu {
                    kind,
                    row_key: None,
                    space_id: Some("s1".into()),
                    item_id: None,
                    chat_id: Some(CHAT_API.into()),
                    entries: Vec::new(),
                    status_entries: Vec::new(),
                };
                shell.add_sidebar_chat_entries(&mut menu, cx);
                menu.entries.into_iter().find(|e| e.id == "open-successor").map(|e| (e.label.to_string(), e.action))
            })
        };
        assert_eq!(entry(&shell, cx, MenuKind::Chat), None, "nothing was handed off");
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.chats.iter_mut().find(|chat| chat.id == CHAT_UI).unwrap().hand_off_from = Some(CHAT_API.into());
            });
        });
        assert_eq!(entry(&shell, cx, MenuKind::Chat), None, "the source is not archived");
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| state.chats.iter_mut().find(|chat| chat.id == CHAT_API).unwrap().archived = true);
        });
        assert_eq!(
            entry(&shell, cx, MenuKind::Chat),
            Some(("Open successor".to_owned(), MenuAction::OpenSuccessor(CHAT_UI.into())))
        );
        assert_eq!(entry(&shell, cx, MenuKind::Manager), None, "managers are not handed off this way");
    }

    #[gpui::test]
    fn a_successful_hand_off_opens_the_successor_and_shows_a_notice_with_open(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(|_, _| Ok(successor_reply("successor"))));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| state.work_outline_actions_override = Some(actions));
            shell.open_hand_off(CHAT_API.into(), cx);
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.work_outline_modal.is_none());
            let notice = shell.notice.as_ref().expect("a notice");
            assert_eq!(notice.text.as_ref(), "Handed off to a new chat");
            assert_eq!(notice.action.as_ref().map(|(label, chat)| (label.as_ref(), chat.as_str())), Some(("Open", "successor")));
        });
        // (The strip itself is drawn with the Shell's overlays, which this harness does not
        // render; the ui-driver flow checks it on screen.)
        // A second notice replaces the first.
        shell.update(cx, |shell, cx| shell.show_notice("Another", None, cx));
        shell.read_with(cx, |shell, _| assert_eq!(shell.notice.as_ref().unwrap().text.as_ref(), "Another"));
    }

    #[gpui::test]
    fn a_lost_reply_counts_as_done_once_the_successor_is_in_the_chat_list(cx: &mut gpui::TestAppContext) {
        let (shell, cx) = super::super::chat_item_tests::mount(cx, CHAT_API, false, |_| {});
        let operation = Arc::new(Mutex::new(None::<String>));
        let seen = operation.clone();
        let actions = crate::work_outline::actions::WorkOutlineActions::scripted(Arc::new(move |_, params| {
            *seen.lock().unwrap() = params["operationId"].as_str().map(str::to_owned);
            Err(mast_rpc::RpcError::Transport("reply lost".into()))
        }));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| state.work_outline_actions_override = Some(actions));
            shell.open_hand_off(CHAT_API.into(), cx);
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        // Nothing made yet: the dialog stays and says why.
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::HandOff(dialog)) = &shell.work_outline_modal else { panic!() };
            assert!(dialog.error.is_some());
        });
        // The engine had made the successor after all; the retry sees it.
        let successor = mast_proto::derive_id(operation.lock().unwrap().as_deref().unwrap(), mast_proto::roles::CHAT);
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                let mut made = state.chats.iter().find(|chat| chat.id == CHAT_UI).unwrap().clone();
                made.id = successor.clone();
                state.chats.push(made);
            });
            shell.submit_hand_off(cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(shell.work_outline_modal.is_none(), "the lost reply was a success");
            assert!(shell.notice.is_some());
        });
    }
}
