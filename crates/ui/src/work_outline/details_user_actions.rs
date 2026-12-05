//! Work Item Details → Milestone 4: the Space-level **Required actions**
//! section (the shared [`RequiredActionsList`] scoped to this item's subtree,
//! or the whole Space on the Space-root variant), the completion
//! confirmation for an item with open requests, the "Created by" line for
//! agent-created items, and the nonmodal **Proposed instructions** review.
//!
//! Proposals stay out of the way until the user opens them (a compact
//! indicator on Outline rows and in the origin Chat's header leads here).
//! Review shows the editable text, the target scope, the descendants the
//! instruction would reach, and the proposing Chat. Approve sends the
//! reviewed text (`approveWorkItemInstructionProposal`), first through the
//! drift confirmation when it changes an assigned Chat's effective
//! instructions; Reject takes an optional reason. Pending, approved, and
//! rejected outcomes stay listed (history collapsed).
use super::*;

use mast_proto::{
    ApproveWorkItemInstructionProposalParams, ProposalAction,
    RejectWorkItemInstructionProposalParams, WorkItemInstructionProposalView, WorkOutlineActorKind,
    WorkOutlineErrorCode,
};

use crate::work_outline::proposal_diff::{self, DiffKind, ProposalGroup, Standing};

use crate::work_outline::actions::{OperationSlot, instruction_error_text};
use crate::work_outline::instructions::{self, OutlineChange};
use crate::work_outline::required_actions::{self, RequestScope, SpaceSnapshot};
use crate::work_outline::required_actions_view::{RequiredActionsEvent, RequiredActionsList};

/// The proposal under review (one at a time).
#[derive(Debug, Clone)]
pub(crate) struct ProposalReview {
    pub proposal_id: String,
    /// The proposed text (dirty = the input differs).
    pub original: String,
    /// The reject reason field is open.
    pub rejecting: bool,
    /// Approve: reused across retries of the same reviewed text.
    pub approve_op: OperationSlot,
    /// Reject: reused across retries of the same reason.
    pub reject_op: OperationSlot,
}

impl WorkItemDetails {
    /// The embedded Required Actions list for this surface's scope.
    pub(super) fn new_required_actions(
        state: &Entity<AppState>,
        space_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) -> (Entity<RequiredActionsList>, Subscription) {
        let scope = if item_id == SPACE_ROOT_ITEM_ID {
            RequestScope::Space(space_id.to_owned())
        } else {
            RequestScope::Subtree {
                space_id: space_id.to_owned(),
                item_id: item_id.to_owned(),
            }
        };
        let list = cx.new(|cx| RequiredActionsList::new(state.clone(), scope, false, cx));
        let events = cx.subscribe(&list, |this: &mut Self, _, event, cx| match event {
            RequiredActionsEvent::OpenChat(chat_id) => {
                cx.emit(DetailsEvent::OpenChat(chat_id.clone()))
            }
            RequiredActionsEvent::OpenItem { space_id, item_id } => {
                cx.emit(DetailsEvent::OpenItem {
                    space_id: space_id.clone(),
                    item_id: item_id.clone(),
                })
            }
            RequiredActionsEvent::OpenDirectives { .. } => {
                this.reveal_section("directives", cx);
                cx.notify();
            }
            RequiredActionsEvent::OpenDirectiveDiff { space_id, item_id } => {
                cx.emit(DetailsEvent::OpenDirectiveDiff {
                    space_id: space_id.clone(),
                    item_id: item_id.clone(),
                })
            }
            RequiredActionsEvent::OpenProposals { .. } | RequiredActionsEvent::Close => {}
        });
        (list, events)
    }

    #[cfg(test)]
    pub(crate) fn required_actions_list(&self) -> Entity<RequiredActionsList> {
        self.required_actions.clone()
    }

    /// Whether a section is open on this page by the stored choice or its
    /// default in the current layout, as drawn (tests).
    #[cfg(test)]
    pub(crate) fn section_is_open(&self, id: &str, cx: &gpui::App) -> bool {
        let side_column = cx.try_global::<crate::theme::Theme>().is_none_or(|theme| theme.ui_style.behavior.side_column);
        self.sections.is_open_in_layout(self.detail_kind(), id, false, side_column)
    }

    /// Store a section's open choice the way a header click does (tests).
    #[cfg(test)]
    pub(crate) fn store_section_choice(&mut self, id: &'static str, open: bool, cx: &mut Context<Self>) {
        let dir = self.state.read(cx).data_dir.clone();
        self.sections.ensure_loaded(dir.as_deref());
        let kind = self.detail_kind();
        self.sections.set(kind, id, open, dir.as_deref());
        cx.notify();
    }

    /// Expand all (`true`) or Collapse all (`false`), as the action bar's buttons
    /// do; the Space root has no such buttons (tests).
    #[cfg(test)]
    pub(crate) fn set_all_sections_for_test(&mut self, open: bool, cx: &mut Context<Self>) {
        self.set_all_sections(open, cx);
    }

    /// Whether a section is forced open by its page state right now (tests).
    #[cfg(test)]
    pub(crate) fn forced_sections_for_test(&self) -> &std::collections::HashSet<&'static str> {
        &self.forced_sections
    }

    /// Whether any expander inside a section is open (tests).
    #[cfg(test)]
    pub(crate) fn any_nested_expanded_for_test(&self) -> bool {
        !self.instructions_expanded.is_empty() || !self.templates.expanded.is_empty()
    }

    /// Open a nested expander of the instructions and templates sections
    /// without a click, as a user would (tests).
    #[cfg(test)]
    pub(crate) fn expand_nested_for_test(&mut self, cx: &mut Context<Self>) {
        self.instructions_expanded.insert("fixture-instruction".into());
        self.templates.expanded.insert("fixture-template".into());
        cx.notify();
    }

    /// Whether a section is open now (tests).
    #[cfg(test)]
    pub(crate) fn section_open_for_test(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        self.section_open(id, false, cx)
    }

    /// Open a section for this session only, as an indicator or a result does (tests).
    #[cfg(test)]
    pub(crate) fn reveal_section_for_test(&mut self, id: &str, cx: &mut Context<Self>) {
        self.reveal_section(id, cx);
        cx.notify();
    }

    /// A section header's focus handle (tests); it must have been drawn.
    #[cfg(test)]
    pub(crate) fn section_focus_for_test(&self, id: &'static str) -> gpui::FocusHandle {
        self.section_focus.get(id).expect("the section header has been drawn").clone()
    }

    /// Reveal the Directives section (directive notices, the Manager chat's chip).
    pub(crate) fn open_directives(&mut self, cx: &mut Context<Self>) {
        self.reveal_section("directives", cx);
        cx.notify();
    }

    /// Expand Proposed instructions (the Outline / chat-header indicators).
    pub(crate) fn open_proposals(&mut self, cx: &mut Context<Self>) {
        self.reveal_section("proposals", cx);
        cx.notify();
    }

    fn chat_label(&self, chat_id: Option<&str>) -> (String, bool) {
        match chat_id.and_then(|id| self.chats.iter().find(|chat| chat.id == id)) {
            Some(chat) if !chat.archived => (chat.title.clone(), true),
            _ if chat_id.is_some() => (required_actions::CHAT_UNAVAILABLE.to_owned(), false),
            _ => ("an agent".to_owned(), false),
        }
    }

    // ----------------------------------------------------------------------
    // Completion with open requests
    // ----------------------------------------------------------------------

    /// Completing an item that still has open requests asks first; confirm
    /// completes and resolves them (`resolveOpenRequests: true`).
    pub(super) fn request_completion(&mut self, cx: &mut Context<Self>) {
        let open = self
            .item()
            .map_or(0, |item| item.rollup.unresolved_user_action_count as usize);
        if open == 0 {
            self.send_completion(false, cx);
            return;
        }
        self.confirm_completion(open, cx);
    }

    fn confirm_completion(&mut self, open: usize, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        let noun = instructions::plural(
            open,
            "open user action request",
            "open user action requests",
        );
        let request = WorkOutlineConfirmRequest {
            title: "Complete with open requests?".into(),
            body: format!(
                "This work item has {noun}. Completing it resolves {} and records the resolution \
                 in Required Actions.",
                if open == 1 { "it" } else { "them" }
            )
            .into(),
            confirm_label: "Complete and resolve".into(),
            cancel_label: "Cancel".into(),
            destructive: false,
            on_decision: Box::new(move |confirmed, _window, cx| {
                if confirmed {
                    weak.update(cx, |this, cx| this.send_completion(true, cx))
                        .ok();
                }
            }),
        };
        if let Some(shell) = self.shell.upgrade() {
            shell.update(cx, |shell, cx| shell.open_work_outline_confirm(request, cx));
            return;
        }
        #[cfg(test)]
        {
            self.captured_confirm = Some(request);
        }
        #[cfg(not(test))]
        {
            drop(request);
            self.error = Some("Completing needs the app window to confirm".into());
            cx.notify();
        }
    }

    fn send_completion(&mut self, resolve_open_requests: bool, cx: &mut Context<Self>) {
        let task =
            self.state
                .read(cx)
                .work_outline_actions()
                .update_work_item(UpdateWorkItemParams {
                    work_item_id: self.item_id.clone(),
                    changes: WorkItemChanges {
                        status: Some(WorkItemStatus::Completed),
                        resolve_open_requests,
                        ..Default::default()
                    },
                    operation_id: new_operation_id(),
                });
        let key = "status".to_owned();
        if !self.in_flight.insert(key.clone()) {
            return;
        }
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.in_flight.remove(&key);
                match result {
                    Ok(_) => {}
                    // A request arrived after the click: ask with the host's count.
                    Err(error)
                        if error.code == WorkOutlineErrorCode::OpenUserActionRequests
                            && !resolve_open_requests =>
                    {
                        let open = error.open_request_count().unwrap_or(1);
                        this.confirm_completion(open, cx);
                    }
                    Err(error) => this.error = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ----------------------------------------------------------------------
    // Proposals
    // ----------------------------------------------------------------------

    /// The proposal review whose text differs from the proposal.
    pub(crate) fn proposal_review_dirty(&self, cx: &gpui::App) -> bool {
        self.proposal_review.as_ref().is_some_and(|review| {
            self.proposal_input.read(cx).text().trim() != review.original.trim()
        })
    }

    fn proposal(&self, id: &str) -> Option<WorkItemInstructionProposalView> {
        self.snapshot.as_ref()?.instruction_proposal(id).cloned()
    }

    /// Open the review of `proposal_id` with its text in the editor. A dirty
    /// review of another proposal is never replaced silently.
    pub(crate) fn begin_proposal_review(
        &mut self,
        proposal_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.proposal_review_dirty(cx) {
            self.proposals_error = Some("Approve, reject, or cancel the open review first".into());
            cx.notify();
            return;
        }
        let Some(proposal) = self.proposal(&proposal_id) else {
            return;
        };
        self.reveal_section("proposals", cx);
        self.proposals_error = None;
        self.proposal_review = Some(ProposalReview {
            proposal_id,
            original: proposal.text.clone(),
            rejecting: false,
            approve_op: OperationSlot::default(),
            reject_op: OperationSlot::default(),
        });
        self.proposal_input
            .update(cx, |input, cx| input.set_text(proposal.text, cx));
        self.reason_input
            .update(cx, |input, cx| input.set_text("", cx));
        let handle = self.proposal_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Tests drive the review editor through this.
    #[cfg(test)]
    pub(crate) fn set_proposal_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.proposal_input
            .update(cx, |input, cx| input.set_text(text, cx));
    }

    #[cfg(test)]
    pub(crate) fn set_reject_reason(&mut self, text: &str, cx: &mut Context<Self>) {
        self.reason_input
            .update(cx, |input, cx| input.set_text(text, cx));
    }

    pub(crate) fn cancel_proposal_review(&mut self, cx: &mut Context<Self>) {
        self.proposal_review = None;
        self.proposals_error = None;
        cx.notify();
    }

    /// The drift-confirmed change accepting `proposal` with `text` makes.
    fn proposal_change(
        &self,
        proposal: &WorkItemInstructionProposalView,
        text: &str,
    ) -> OutlineChange {
        match (proposal.action, proposal.instruction_id.clone()) {
            (ProposalAction::Edit, Some(instruction_id)) => OutlineChange::EditInstruction {
                instruction_id,
                text: text.to_owned(),
            },
            (ProposalAction::Remove, Some(instruction_id)) => {
                OutlineChange::ArchiveInstruction { instruction_id }
            }
            _ => OutlineChange::AddInstruction {
                work_item_id: required_actions::proposal_target_item(proposal).map(str::to_owned),
                text: text.to_owned(),
            },
        }
    }

    /// Approve with the reviewed text, through the drift confirmation when
    /// the change affects an assigned Chat's effective instructions.
    pub(crate) fn approve_proposal(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.proposal_review.clone() else {
            return;
        };
        let Some(proposal) = self.proposal(&review.proposal_id) else {
            self.proposals_error = Some("That proposal is gone".into());
            cx.notify();
            return;
        };
        let text = self.proposal_input.read(cx).text().trim().to_owned();
        if text.is_empty() {
            self.proposals_error = Some("Enter the instruction text".into());
            cx.notify();
            return;
        }
        let max = mast_proto::user_action_limits::MAX_PROPOSAL_TEXT_CHARS;
        let chars = text.chars().count();
        if chars > max {
            self.proposals_error = Some(format!(
                "This instruction is {chars} characters; the limit is {max}"
            ));
            cx.notify();
            return;
        }
        self.accept_with(proposal, text, cx);
    }

    /// Accept an edit or remove as proposed (no editor). A stale proposal is
    /// applied anyway: the card already showed the three-way view.
    pub(crate) fn accept_proposal(&mut self, proposal_id: &str, cx: &mut Context<Self>) {
        let Some(proposal) = self.proposal(proposal_id) else {
            self.proposals_error = Some("That proposal is gone".into());
            cx.notify();
            return;
        };
        let text = proposal.text.clone();
        self.accept_with(proposal, text, cx);
    }

    /// Accept all pending instruction proposals for this work item (or Space root).
    pub(crate) fn accept_all_proposals(&mut self, cx: &mut Context<Self>) {
        let scope_item = (!self.is_space_root()).then_some(self.item_id.as_str());
        let pending: Vec<WorkItemInstructionProposalView> = self
            .snapshot
            .as_ref()
            .map(|snapshot| {
                required_actions::proposals_for(snapshot, scope_item)
                    .filter(|p| required_actions::is_pending(p))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for proposal in pending {
            let text = proposal.text.clone();
            let allow_stale = self.snapshot.as_ref().is_some_and(|snapshot| {
                matches!(
                    proposal_diff::standing(snapshot, &proposal),
                    Standing::Stale { .. }
                )
            });
            self.send_approve(proposal.id, text, allow_stale, false, cx);
        }
    }

    fn accept_with(
        &mut self,
        proposal: WorkItemInstructionProposalView,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let allow_stale = self.snapshot.as_ref().is_some_and(|snapshot| {
            matches!(
                proposal_diff::standing(snapshot, &proposal),
                Standing::Stale { .. }
            )
        });
        let change = self.proposal_change(&proposal, &text);
        let proposal_id = proposal.id.clone();
        self.with_drift_confirm(change, cx, move |this, cx| {
            this.send_approve(proposal_id, text, allow_stale, false, cx)
        });
    }

    fn accept_template_proposal(&mut self, proposal_id: &str, project_only: bool, cx: &mut Context<Self>) {
        let Some(proposal) = self.proposal(proposal_id) else { return; };
        let stale = self.snapshot.as_ref().is_some_and(|snapshot| matches!(proposal_diff::standing(snapshot, &proposal), Standing::Stale { .. }));
        self.send_approve(proposal.id, proposal.text, stale, project_only, cx);
    }

    /// Dismiss without a reason (an edit or remove card's one-click path).
    pub(crate) fn dismiss_proposal(&mut self, proposal_id: &str, cx: &mut Context<Self>) {
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .reject_instruction_proposal(RejectWorkItemInstructionProposalParams {
                proposal_id: proposal_id.to_owned(),
                reason: None,
                operation_id: new_operation_id(),
            });
        self.run_proposal(format!("proposal:{proposal_id}"), task, cx);
    }

    fn send_approve(
        &mut self,
        proposal_id: String,
        text: String,
        allow_stale: bool,
        project_only: bool,
        cx: &mut Context<Self>,
    ) {
        let operation_id = match self.proposal_review.as_mut() {
            Some(review) if review.proposal_id == proposal_id => review.approve_op.id_for(&text),
            _ => new_operation_id(),
        };
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .approve_instruction_proposal(ApproveWorkItemInstructionProposalParams {
                proposal_id: proposal_id.clone(),
                approved_text: text,
                placement: None,
                allow_stale,
                project_only,
                operation_id,
            });
        self.run_proposal(format!("proposal:{proposal_id}"), task, cx);
    }

    /// Open the optional-reason field (first click) or reject (second).
    pub(crate) fn reject_proposal(&mut self, cx: &mut Context<Self>) {
        let Some(review) = self.proposal_review.as_mut() else {
            return;
        };
        if !review.rejecting {
            review.rejecting = true;
            cx.notify();
            return;
        }
        let reason: String = self
            .reason_input
            .read(cx)
            .text()
            .trim()
            .chars()
            .take(mast_proto::user_action_limits::MAX_NOTE_CHARS)
            .collect();
        let review = self.proposal_review.as_mut().expect("checked above");
        let operation_id = review.reject_op.id_for(&reason);
        let proposal_id = review.proposal_id.clone();
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .reject_instruction_proposal(RejectWorkItemInstructionProposalParams {
                proposal_id: proposal_id.clone(),
                reason: (!reason.is_empty()).then_some(reason),
                operation_id,
            });
        self.run_proposal(format!("proposal:{proposal_id}"), task, cx);
    }

    fn run_proposal(
        &mut self,
        key: String,
        task: super::super::actions::ActionTask,
        cx: &mut Context<Self>,
    ) {
        if !self.in_flight.insert(key.clone()) {
            return;
        }
        self.proposals_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.in_flight.remove(&key);
                match result {
                    Ok(_) => this.proposal_review = None,
                    Err(error) => this.proposals_error = Some(instruction_error_text(&error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ----------------------------------------------------------------------
    // Rendering
    // ----------------------------------------------------------------------

    /// "Created by an agent in <Chat>" for agent-created items.
    pub(super) fn render_created_by(
        &self,
        item: &WorkItemView,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let actor = item.created_by.as_ref()?;
        if actor.kind != WorkOutlineActorKind::Agent {
            return None;
        }
        let (label, available) = self.chat_label(actor.chat_id.as_deref());
        let chat_id = actor.chat_id.clone();
        Some(
            div()
                .debug_selector(|| "work-item-created-by".into())
                .flex()
                .items_center()
                .gap(px(4.0))
                .text_size(crate::typography::ui_rems(10.5))
                .text_color(theme.text_faint)
                .child("Created by an agent in")
                .child(
                    div()
                        .id("work-item-created-by-chat")
                        .debug_selector(|| "work-item-created-by-chat".into())
                        .min_w_0()
                        .truncate()
                        .when(available, |el| {
                            el.cursor_pointer()
                                .text_color(theme.text_muted)
                                .hover(|el| el.text_color(theme.text))
                        })
                        .when(!available, |el| el.italic())
                        .child(SharedString::from(label))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if let (true, Some(chat_id)) = (available, chat_id.clone()) {
                                cx.emit(DetailsEvent::OpenChat(chat_id));
                            }
                        })),
                )
                .into_any_element(),
        )
    }

    /// The Required actions section (summary chip with the open count; forced
    /// open while something is open). On the Space root the merged-handoff
    /// setting stays below it, visible whether the section is open or not.
    /// Give the Required Actions list this item's snapshot and chats.
    pub(super) fn feed_required_actions(&mut self, snapshot: &Arc<WorkOutlineSnapshot>, cx: &mut Context<Self>) {
        let label = self
            .state
            .read(cx)
            .space_row(&self.space_id)
            .map(|space| space.display_name().to_owned())
            .unwrap_or_default();
        let spaces = vec![SpaceSnapshot {
            space_id: self.space_id.clone(),
            label,
            snapshot: snapshot.clone(),
        }];
        let chats = self.chats.clone();
        self.required_actions
            .update(cx, |list, _| list.set_data(spaces, chats));
    }

    pub(super) fn render_required_actions_section(
        &mut self,
        snapshot: &Arc<WorkOutlineSnapshot>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.feed_required_actions(snapshot, cx);
        let rows = self.required_actions.read(cx).rows();
        let open_count = rows.open.len();
        // A Reply & resolve keeps the section open so its Open chat link
        // stays in reach after the last open request resolved.
        let forced_open = open_count > 0 || self.required_actions.read(cx).has_replied();
        let chip = if open_count > 0 {
            crate::components::SummaryChip::attention(format!("{open_count} open"))
        } else {
            crate::components::SummaryChip::neutral("0 open")
        };
        let resolve_merged = snapshot.space_settings.resolve_merged_handoffs;
        // The Space Manager's read-only Details (the embedded Space root)
        // leaves the Space setting out; it lives on the Space root page.
        let is_space_root = self.item_id == SPACE_ROOT_ITEM_ID && !self.embedded;
        let section = self.section(
            "required-actions",
            "Required actions",
            vec![chip],
            forced_open,
            theme,
            cx,
            |this, cx| {
                // The Item tab beside a chat explains an ask; the full page
                // explains the section.
                let explainer = if this.embedded {
                    &crate::guided_help::ITEM_PANE_ASK
                } else {
                    &crate::guided_help::ITEM_REQUIRED_ACTIONS
                };
                let theme = Theme::of(cx).clone();
                div()
                    .flex()
                    .flex_col()
                    .children(crate::components::explainer(explainer, &theme, cx))
                    .child(this.required_actions.clone())
                    .into_any_element()
            },
        );
        Some(
            div()
                .debug_selector(|| "work-item-required-actions".into())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(section)
                .when(is_space_root, |el| el.child(
                    div()
                        .id("resolve-merged-handoffs")
                        .debug_selector(|| "resolve-merged-handoffs".into())
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.text_muted)
                        .cursor_pointer()
                        .child(if resolve_merged { "☑ Resolve handoffs when their PR merges" } else { "☐ Resolve handoffs when their PR merges" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let task = this.state.read(cx).work_outline_actions().mutate(
                                mast_proto::WorkOutlineMutation::SetResolveMergedHandoffs(
                                    mast_proto::work_outline::SetResolveMergedHandoffsParams {
                                        space_id: this.space_id.clone(), enabled: !resolve_merged,
                                        operation_id: crate::work_outline::actions::new_operation_id(),
                                    }
                                )
                            );
                            cx.spawn(async move |this, cx| {
                                let result = task.await;
                                this.update(cx, |this, cx| {
                                    if let Err(error) = result { this.error = Some(error.message); }
                                    cx.notify();
                                }).ok();
                            }).detach();
                        }))
                ))
                .into_any_element(),
        )
    }

    /// Proposed instructions for this scope; `None` when there are none.
    pub(super) fn render_proposals_section(
        &mut self,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scope_item = (!self.is_space_root()).then_some(self.item_id.as_str());
        let proposals: Vec<WorkItemInstructionProposalView> =
            required_actions::proposals_for(snapshot, scope_item)
                .cloned()
                .collect();
        if proposals.is_empty() {
            return None;
        }
        let (pending, reviewed): (Vec<_>, Vec<_>) = proposals
            .into_iter()
            .partition(required_actions::is_pending);
        let chip = if pending.is_empty() {
            crate::components::SummaryChip::neutral("0 pending")
        } else {
            crate::components::SummaryChip::attention(format!("{} pending", pending.len()))
        };
        let forced_open = self.proposal_review.is_some();
        let now = chrono::Utc::now();
        let section = self.section(
            "proposals",
            "Proposed instructions",
            vec![chip],
            forced_open,
            theme,
            cx,
            |this, cx| {
                let mut section = crate::components::outline_detail_section(theme);
                if pending.is_empty() {
                    section = section.child(
                        crate::components::outline_section_message("No pending proposals".into(), theme.text_faint, theme),
                    );
                } else if pending.len() > 1 {
                    section = section.child(
                        div()
                            .flex()
                            .justify_end()
                            .mb(px(4.0))
                            .child(
                                crate::work_outline::hints::details_button(
                                    "work-item-proposals-accept-all",
                                    "Accept all updates",
                                    theme,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.accept_all_proposals(cx);
                                })),
                            ),
                    );
                }
                section = section.children(this.render_pending_proposal_groups(pending, snapshot, theme, cx));
                if !reviewed.is_empty() {
                    let history_open = this.proposal_history_open;
                    section = section.child(
                        crate::components::outline_proposal_history(reviewed.len(), history_open, theme)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.proposal_history_open = !this.proposal_history_open;
                                cx.notify();
                            })),
                    );
                    if history_open {
                        for proposal in reviewed {
                            section = section.child(Self::render_reviewed_proposal(&proposal, now, theme));
                        }
                    }
                }
                if let Some(error) = this.proposals_error.clone() {
                    section = section.child(
                        crate::components::outline_section_message(error, theme.warning, theme)
                            .debug_selector(|| "work-item-proposals-error".into()),
                    );
                }
                section.into_any_element()
            },
        );
        Some(
            crate::components::outline_proposal_section(theme)
                .child(section)
                .into_any_element(),
        )
    }

    pub(super) fn render_pending_proposal_groups(
        &self,
        proposals: Vec<WorkItemInstructionProposalView>,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let now = chrono::Utc::now();
        proposal_diff::group_pending(proposals)
            .into_iter()
            .map(|group| {
                let target_item = required_actions::proposal_target_item(&group.proposals[0]);
                let target_label = match target_item {
                    Some(id) => model::path_label(
                        model::item_path(snapshot, id)
                            .iter()
                            .map(|item| item.title.as_str()),
                    ),
                    None => "Space root".to_owned(),
                };
                let reach = instructions::affected_descendant_count(snapshot, target_item);
                self.render_proposal_group(group, snapshot, &target_label, reach, now, theme, cx)
            })
            .collect()
    }

    /// One group of pending proposals. Edits and removes of one instruction
    /// share a header with that instruction's current text; an add is alone.
    #[allow(clippy::too_many_arguments)]
    fn render_proposal_group(
        &self,
        group: ProposalGroup,
        snapshot: &WorkOutlineSnapshot,
        target_label: &str,
        reach: usize,
        now: chrono::DateTime<chrono::Utc>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut column = crate::components::outline_detail_section(theme);
        if let Some(instruction_id) = group.instruction_id.as_deref() {
            let current = snapshot
                .instructions
                .iter()
                .find(|i| i.id == instruction_id)
                .map(|i| i.text.clone())
                .or_else(|| group.proposals[0].base_text.clone())
                .unwrap_or_default();
            let count = group.proposals.len();
            let selector = format!("work-item-proposal-group-{instruction_id}");
            column = crate::components::outline_proposal_summary(selector, count, current, theme);
        }
        for proposal in &group.proposals {
            column = column.child(self.render_pending_proposal(
                proposal,
                snapshot,
                target_label,
                reach,
                now,
                theme,
                cx,
            ));
        }
        column.into_any_element()
    }

    /// An inline diff: added words tinted, removed words struck through.
    fn rationale_line(
        proposal: &WorkItemInstructionProposalView,
        theme: &Theme,
    ) -> Option<AnyElement> {
        let rationale = proposal.rationale.as_deref().filter(|r| !r.is_empty())?;
        let selector = format!("work-item-proposal-rationale-{}", proposal.id);
        Some(
            crate::components::outline_proposal_rationale(selector, rationale.to_owned(), theme)
                .into_any_element(),
        )
    }

    /// The body of a pending edit or remove card: the diff (or the struck
    /// instruction) and, when the instruction changed since the proposal,
    /// the three-way view.
    fn modification_body(
        proposal: &WorkItemInstructionProposalView,
        standing: &Standing,
        theme: &Theme,
    ) -> AnyElement {
        let id = &proposal.id;
        let base = proposal.base_text.clone().unwrap_or_default();
        let proposed = |runs_from: &str| {
            if proposal.action == ProposalAction::Remove {
                vec![(DiffKind::Removed, runs_from.to_owned())]
            } else {
                proposal_diff::word_diff(runs_from, &proposal.text)
            }
        };
        let mut body = crate::components::outline_proposal_body(theme);
        let label = |text: &'static str| crate::components::outline_execution_line(text.into(), 10.0, theme.text_faint, theme);
        match standing {
            Standing::Current => {
                body = body.child(crate::components::outline_proposal_diff(
                    &proposed(&base),
                    format!("work-item-proposal-diff-{id}"),
                    theme,
                ));
            }
            Standing::Stale { now } => {
                let notice = if now.is_some() {
                    "This instruction changed after the proposal was made. Apply it anyway or dismiss it."
                } else {
                    "This instruction was archived after the proposal was made."
                };
                body = body
                    .child(
                        div()
                            .debug_selector({
                                let selector = format!("work-item-proposal-stale-{id}");
                                move || selector.clone()
                            })
                            .text_size(crate::typography::ui_rems(10.5))
                            .text_color(theme.warning)
                            .child(notice),
                    )
                    .child(label("When proposed"))
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(12.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(base.clone())),
                    );
                if let Some(now) = now {
                    body = body
                        .child(label("Now (changes since)"))
                        .child(crate::components::outline_proposal_diff(
                            &proposal_diff::word_diff(&base, now),
                            format!("work-item-proposal-now-{id}"),
                            theme,
                        ));
                }
                body = body
                    .child(label(if proposal.action == ProposalAction::Remove {
                        "Proposed: remove"
                    } else {
                        "Proposed (against when proposed)"
                    }))
                    .child(crate::components::outline_proposal_diff(
                        &proposed(&base),
                        format!("work-item-proposal-diff-{id}"),
                        theme,
                    ));
            }
        }
        if let Some(line) = Self::rationale_line(proposal, theme) {
            body = body.child(line);
        }
        body.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pending_proposal(
        &self,
        proposal: &WorkItemInstructionProposalView,
        snapshot: &WorkOutlineSnapshot,
        target_label: &str,
        reach: usize,
        now: chrono::DateTime<chrono::Utc>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = proposal.id.clone();
        let replaces = required_actions::superseded_proposal_note(snapshot, proposal).map(|note| {
            crate::components::outline_proposal_rationale(format!("work-item-proposal-replaces-{id}"), note, theme)
                .into_any_element()
        });
        let (chat, available) = self.chat_label(proposal.source_ref.chat_id.as_deref());
        let reviewing = self
            .proposal_review
            .as_ref()
            .filter(|review| review.proposal_id == id);
        let busy = self.in_flight.contains(&format!("proposal:{id}"));
        let open_chat = proposal.source_ref.chat_id.clone();
        let provenance = crate::components::outline_proposal_provenance(theme)
            .child("Proposed by")
            .child(
                div()
                    .id(SharedString::from(format!("work-item-proposal-chat-{id}")))
                    .min_w_0()
                    .max_w(px(160.0))
                    .truncate()
                    .when(available, |el| {
                        el.cursor_pointer()
                            .text_color(theme.text_muted)
                            .hover(|el| el.text_color(theme.text))
                    })
                    .when(!available, |el| el.italic())
                    .child(SharedString::from(chat))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if let (true, Some(chat_id)) = (available, open_chat.clone()) {
                            cx.emit(DetailsEvent::OpenChat(chat_id));
                        }
                    })),
            )
            .child("\u{b7}")
            .child(SharedString::from(required_actions::age_label(
                proposal.created_at,
                now,
            )));
        let selector = format!("work-item-proposal-{id}");
        let mut row = crate::components::outline_proposal_row(selector, theme)
            .child(provenance);
        let is_modification = proposal.action != ProposalAction::Add;
        if proposal.target.scope == mast_proto::work_outline_user_actions::ProposalTargetScope::ChildTemplate {
            fn count_followers(snapshot: &WorkOutlineSnapshot, parent: &str, node: &mast_proto::work_outline_container_templates::RuleNode, target: &str) -> usize {
                snapshot.items.iter().filter(|item| item.archived_at.is_none()
                    && item.parent_work_item_id.as_deref() == Some(parent)
                    && item.template_node_id.as_deref() == Some(node.id.as_str()))
                    .map(|item| usize::from(node.id == target) + node.children.iter().map(|child| count_followers(snapshot, &item.id, child, target)).sum::<usize>())
                    .sum()
            }
            let legacy_root = proposal.target.rule_node_id.is_none() && proposal.target.rule_node_path.is_empty()
                && proposal.action == ProposalAction::Add
                && proposal.target.work_item_id.as_deref().and_then(|id| snapshot.item(id))
                    .is_some_and(|item| item.parent_work_item_id == proposal.target.container_work_item_id);
            let rule = proposal.target.rule_node_id.as_deref().or_else(|| legacy_root.then(||
                proposal.target.container_work_item_id.as_deref().and_then(|id| snapshot.item(id))
                    .and_then(|item| item.container_template.as_ref()).map(|template| template.root.id.as_str())).flatten());
            let count = proposal.target.container_work_item_id.as_deref()
                .and_then(|id| snapshot.item(id).map(|item| (id, item)))
                .and_then(|(id, item)| item.container_template.as_ref().zip(rule).map(|(template, rule)| count_followers(snapshot, id, &template.root, rule)))
                .unwrap_or(0);
            let template_id = id.clone();
            let project_id = id.clone();
            let dismiss_id = id.clone();
            let body = if is_modification {
                Self::modification_body(proposal, &proposal_diff::standing(snapshot, proposal), theme)
            } else {
                div().child(SharedString::from(proposal.text.clone())).into_any_element()
            };
            let container = proposal.target.container_work_item_id.as_deref()
                .and_then(|id| snapshot.item(id))
                .map(|item| item.title.as_str()).unwrap_or("Unknown");
            let applies = if rule.is_none() { "Template rule cannot be resolved; apply is unavailable".to_owned() }
                else if legacy_root { "applies to the template root".to_owned() }
                else { format!("applies to {count} items") };
            let resolved = rule.is_some();
            let destination = proposal.target.container_work_item_id.clone()
                .filter(|container| container != &self.item_id && snapshot.item(container).is_some());
            let space_id = self.space_id.clone();
            return row.child(div().debug_selector(|| "child-template-proposal".into())
                .child(div().id(SharedString::from(format!("template-proposal-container-{id}")))
                    .child(div().debug_selector(move || if !resolved { "template-rule-unresolved".into() } else if legacy_root { "template-rule-root".into() } else { "template-rule-resolved".into() })
                        .child(SharedString::from(format!("For the {container} child template · {applies}"))))
                    .when_some(destination, |element, item_id| element
                        .debug_selector({ let selector = format!("template-proposal-container-{id}"); move || selector.clone() })
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(DetailsEvent::OpenProposals {
                            space_id: space_id.clone(), item_id: item_id.clone(),
                        }))))))
                .child(body)
                .child(crate::components::outline_action_row(theme)
                    .when(rule.is_some(), |buttons| buttons.child(crate::work_outline::hints::details_button(SharedString::from(format!("template-apply-{id}")), "Apply to template", theme)
                        .debug_selector({ let selector = format!("template-apply-{id}"); move || selector.clone() })
                        .on_click(cx.listener(move |this, _, _, cx| this.accept_template_proposal(&template_id, false, cx)))))
                    .when(rule.is_some(), |buttons| buttons
                    .child(crate::work_outline::hints::details_button(SharedString::from(format!("project-apply-{id}")), "This project only", theme)
                        .debug_selector({ let selector = format!("project-apply-{id}"); move || selector.clone() })
                        .on_click(cx.listener(move |this, _, _, cx| this.accept_template_proposal(&project_id, true, cx)))))
                    .child(crate::work_outline::hints::details_button(SharedString::from(format!("template-dismiss-{id}")), "Dismiss", theme)
                        .on_click(cx.listener(move |this, _, _, cx| this.dismiss_proposal(&dismiss_id, cx)))))
                .into_any_element();
        }
        let Some(review) = reviewing else {
            let review_id = id.clone();
            if is_modification {
                let standing = proposal_diff::standing(snapshot, proposal);
                let stale = matches!(standing, Standing::Stale { .. });
                let archived = matches!(standing, Standing::Stale { now: None });
                let accept_id = id.clone();
                let dismiss_id = id.clone();
                let accept_label = match (stale, busy) {
                    (_, true) => "Accepting\u{2026}",
                    (true, false) => "Apply anyway",
                    (false, false) => "Accept",
                };
                let mut buttons = crate::components::outline_action_row(theme);
                if !archived {
                    buttons = buttons.child(
                        crate::work_outline::hints::details_button(
                            SharedString::from(format!("work-item-proposal-accept-{id}")),
                            accept_label,
                            theme,
                        )
                        .debug_selector({
                            let selector = format!("work-item-proposal-accept-{id}");
                            move || selector.clone()
                        })
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.accept_proposal(&accept_id, cx)),
                        ),
                    );
                    if proposal.action == ProposalAction::Edit {
                        buttons = buttons.child(
                            crate::work_outline::hints::details_button(
                                SharedString::from(format!("work-item-proposal-review-{id}")),
                                "Edit then accept",
                                theme,
                            )
                            .debug_selector({
                                let selector = format!("work-item-proposal-review-{id}");
                                move || selector.clone()
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.begin_proposal_review(review_id.clone(), window, cx)
                                },
                            )),
                        );
                    }
                }
                buttons = buttons.child(
                    crate::work_outline::hints::details_button(
                        SharedString::from(format!("work-item-proposal-dismiss-{id}")),
                        "Dismiss",
                        theme,
                    )
                    .debug_selector({
                        let selector = format!("work-item-proposal-dismiss-{id}");
                        move || selector.clone()
                    })
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.dismiss_proposal(&dismiss_id, cx)),
                    ),
                );
                return row
                    .child(Self::modification_body(proposal, &standing, theme))
                    .children(replaces)
                    .child(buttons)
                    .into_any_element();
            }
            return row
                .child(
                    div()
                        .text_size(crate::typography::ui_rems(12.0))
                        .text_color(theme.text)
                        .child(SharedString::from(proposal.text.clone())),
                )
                .children(Self::rationale_line(proposal, theme))
                .children(replaces)
                .child(
                    div().child(
                        crate::work_outline::hints::details_button(
                            SharedString::from(format!("work-item-proposal-review-{id}")),
                            "Review",
                            theme,
                        )
                        .debug_selector({
                            let selector = format!("work-item-proposal-review-{id}");
                            move || selector.clone()
                        })
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.begin_proposal_review(review_id.clone(), window, cx)
                            },
                        )),
                    ),
                )
                .into_any_element();
        };
        let rejecting = review.rejecting;
        row = row
            .child(Self::editor_frame(
                &self.proposal_input,
                &self.proposal_skills,
                "work-item-proposal-editor",
                theme,
            ))
            .child(
                div()
                    .debug_selector(|| "work-item-proposal-target".into())
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(format!(
                        "Target: {target_label} \u{b7} reaches {}",
                        instructions::plural(
                            reach,
                            "descendant work item",
                            "descendant work items"
                        )
                    ))),
            );
        if rejecting {
            row = row.child(
                div()
                    .debug_selector(|| "work-item-proposal-reason".into())
                    .child(crate::components::outline_input_frame(&self.reason_input, theme)),
            );
        }
        row.child(
            div()
                .flex()
                .gap(px(6.0))
                .when(!rejecting, |el| {
                    el.child(
                        crate::work_outline::hints::details_button(
                            "work-item-proposal-approve",
                            match (busy, is_modification) {
                                (true, _) => "Approving\u{2026}",
                                (false, true) => "Accept",
                                (false, false) => "Approve",
                            },
                            theme,
                        )
                        .debug_selector(|| "work-item-proposal-approve".into())
                        .on_click(cx.listener(|this, _, _, cx| this.approve_proposal(cx))),
                    )
                })
                .child(
                    crate::work_outline::hints::details_button(
                        "work-item-proposal-reject",
                        if rejecting {
                            "Reject"
                        } else {
                            "Reject\u{2026}"
                        },
                        theme,
                    )
                    .debug_selector(|| "work-item-proposal-reject".into())
                    .on_click(cx.listener(|this, _, _, cx| this.reject_proposal(cx))),
                )
                .child(
                    crate::work_outline::hints::details_button("work-item-proposal-cancel", "Cancel", theme)
                        .debug_selector(|| "work-item-proposal-cancel".into())
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_proposal_review(cx))),
                ),
        )
        .into_any_element()
    }

    fn render_reviewed_proposal(
        proposal: &WorkItemInstructionProposalView,
        now: chrono::DateTime<chrono::Utc>,
        theme: &Theme,
    ) -> AnyElement {
        let approved = proposal.status == mast_proto::InstructionProposalStatus::Approved;
        let review = proposal.review.as_ref();
        let mut outcome = format!(
            "{} {}",
            if approved { "Accepted" } else { "Rejected" },
            review.map_or_else(String::new, |review| required_actions::age_label(
                review.at, now
            ))
        );
        if let Some(reason) = review
            .and_then(|review| review.reason.as_deref())
            .filter(|reason| !reason.trim().is_empty())
        {
            outcome.push_str(" \u{b7} ");
            outcome.push_str(reason);
        }
        let selector = format!("work-item-proposal-history-{}", proposal.id);
        div()
            .debug_selector(move || selector.clone())
            .pl(px(14.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text_muted)
                    .child(SharedString::from(match proposal.action {
                        ProposalAction::Add => proposal.text.clone(),
                        ProposalAction::Edit => format!("Edit: {}", proposal.text),
                        ProposalAction::Remove => format!(
                            "Remove: {}",
                            proposal.base_text.clone().unwrap_or_default()
                        ),
                    })),
            )
            .child(
                div()
                    .text_size(crate::typography::ui_rems(10.5))
                    .text_color(if approved {
                        theme.success
                    } else {
                        theme.text_faint
                    })
                    .child(SharedString::from(outcome)),
            )
            .into_any_element()
    }
}
