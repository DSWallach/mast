//! Start Chat from a work item (Work Outline Milestone 3 Part B): the
//! Shell-owned dialog behind the Outline row action, the Work Item Details
//! button, and the palette command.
//!
//! The dialog shows the item path, a prompt (generic composer input: Enter
//! starts, Shift+Enter breaks a line), the agent (the composer's own
//! harness/model/traits picker and Ask/Auto chip, starting from exactly what
//! a brand-new regular chat would use; Tab walks prompt → model → approval,
//! Esc closes an open picker before the dialog), where the
//! Chat will run with its validation on the owning device (blocking, with
//! each error's remediation), the worktree choice when the configuration
//! pins none, and the item's Effective Instructions (expanded with a notice
//! when they changed since the item's last launch). Start calls
//! `CreateChatForWorkItem`; success opens the new Chat. A failed or
//! unknown-outcome start keeps the dialog and retries with the SAME
//! operation id while the inputs are unchanged; a Chat the host created is
//! never deleted (a rejected first Turn offers Open Chat and Retry).
use super::work_outline_ui::WorkOutlineModal;
use super::*;

use std::sync::Arc;

use mast_proto::{
    CreateChatForWorkItemParams, EffectiveInstructionEntry, ExecutionScope,
    ExecutionWorktreeIdentity, PrReference, PrReviewAction, ResolvedExecutionConfiguration,
    ValidateExecutionConfigurationParams, WorkItemLaunchState, WorkItemPrompt, WorkOutlineSnapshot,
};

use crate::composer::skill_completion::{SkillCompletion, SkillInsertion, SkillSource};
use crate::components::shell_parts::{start_chat_note as note, start_chat_section_label as section_label};
use crate::pickers::{Pickers, ReturnComposerFocus};
use crate::work_outline::actions::OperationSlot;
use crate::work_outline::execution::{self as exec, ValidationHeadline, ValidationState};
use crate::work_outline::launch::{self, LaunchFailure, WorktreePick, WorktreeTarget};
use crate::work_outline::model;

/// What a PR-mode Start Chat will launch.
#[derive(Clone)]
pub(super) struct PrLaunch {
    pub(super) reference: PrReference,
    pub(super) action: PrReviewAction,
    /// `(spaceId, workItemId)` the new Chat is filed under.
    pub(super) item: Option<(String, String)>,
}

#[derive(Clone)]
pub(super) struct BranchLaunch {
    pub(super) target: mast_proto::ReviewTarget,
}

/// Unique per submit across dialogs (see [`StartChatDialog::attempt`]).
static NEXT_START_ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) struct StartChatDialog {
    pub(super) space_id: String,
    /// Empty in PR mode without a work item.
    pub(super) item_id: String,
    item_path: String,
    /// Start the project's Manager (its first message creates the role's
    /// Chat) instead of an ordinary Chat in the item.
    pub(super) standing_role: Option<mast_proto::StandingRoleKind>,
    /// The chat of the role an item role (Lead or Coordinator) starts under:
    /// the nearest live Manager or Lead above the item.
    pub(super) role_parent_chat_id: Option<String>,
    /// PR mode: a review of this PR instead of a work-item launch. The
    /// prompt, the checkout and the PR link come from the host's
    /// `StartPrReview` when Start is confirmed; the dialog adds the agent.
    pub(super) pr: Option<PrLaunch>,
    pub(super) branch_review: Option<BranchLaunch>,
    /// The Space's owning device.
    device_id: String,
    pub(super) input: Entity<ComposerInput>,
    /// `/` skill autocomplete on the prompt: the picked agent's skills for
    /// the item's resolved execution root, inserted as the composer does.
    pub(super) skills: Entity<SkillCompletion>,
    /// Folder the skill list comes from (resolved execution root, else the
    /// Space path).
    skill_root: String,
    /// Skill harness while the picker has no harness resolved yet.
    fallback_harness: mast_proto::HarnessId,
    pub(super) worktree_name: Entity<ComposerInput>,
    /// The composer's harness/model picker in launcher mode: a new chat on
    /// the owning device, seeded with the composer's sticky defaults. Its
    /// resolved config is the `ChatConfig` Start sends.
    pub(super) pickers: Entity<Pickers>,
    /// The picker closed through Esc / its chip: focus returns to the prompt
    /// on the next frame (so Enter starts).
    pub(super) focus_prompt_pending: bool,
    /// The account chip's override for this one chat (`None` = the project's
    /// default; `Some(None)` = Default login; `Some(Some(id))` = that
    /// managed account). Pinned when the chat is created.
    pub(super) account_choice: Option<Option<String>>,
    pub(super) account_open: bool,
    sign_in_status: std::collections::HashMap<mast_proto::HarnessId, (bool, std::time::Instant)>,
    sign_in_request_id: uuid::Uuid,
    resolved: Option<ResolvedExecutionConfiguration>,
    pub(super) target: WorktreeTarget,
    /// Worktree choices of the target repository: `None` while describing.
    pub(super) worktrees: Option<Result<Vec<ExecutionWorktreeIdentity>, String>>,
    pub(super) pick: WorktreePick,
    pub(super) validation: ValidationState,
    /// Preview only: the engine's answers were filled in by the scene, so late
    /// replies (the preview has no engine, they fail) leave them alone.
    #[cfg(feature = "snapshot")]
    preview_pinned: bool,
    effective: Vec<EffectiveInstructionEntry>,
    pub(super) instructions_changed: bool,
    pub(super) instructions_open: bool,
    /// Code reviews on a host that runs review agents: the Space's review
    /// launch defaults (empty when the Space sets none or is unknown).
    /// `None` hides the merge-gate toggle and applies no agent.
    pub(super) review_defaults: Option<mast_proto::PrReviewLaunchDefaults>,
    /// A merge-gate review (code reviews only).
    pub(super) merge_gate: bool,
    /// The model came from the Space's review defaults, so a start does not
    /// make it the composer's sticky pick.
    review_model_seeded: bool,
    /// The role's resolved default the agent picker was seeded with, and the
    /// text naming its source. While the picks still equal it, a start does
    /// not make them the composer's sticky picks.
    prefill: Option<super::start_chat_prefill::Prefill>,
    /// Let the host choose the model and agent after resolving the PR's Space.
    use_review_space_defaults: bool,
    /// Why Start cannot work at all (the owner lacks the capability).
    pub(super) launch_blocker: Option<String>,
    op: OperationSlot,
    pub(super) starting: bool,
    /// The submit in flight: a completion applies only to the dialog whose
    /// submit it answers, so a cancelled start that finishes later cannot
    /// clear, overwrite or close a dialog reopened on the same item.
    attempt: u64,
    pub(super) failure: Option<LaunchFailure>,
    /// The host created the Chat but rejected its first Turn:
    /// `(chat id, detail)`.
    pub(super) rejected: Option<(String, String)>,
    _input_events: Subscription,
    _picker_events: Subscription,
    _picker_observe: Subscription,
}

impl StartChatDialog {
    /// Whether a preview scene filled in the engine's answers (always false outside previews).
    fn preview_pinned(&self) -> bool {
        #[cfg(feature = "snapshot")]
        {
            self.preview_pinned
        }
        #[cfg(not(feature = "snapshot"))]
        {
            false
        }
    }

    pub(super) fn input_focus(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }

    /// Where focus starts and returns to: the prompt, or in PR mode (which
    /// has no prompt box) the modal itself so Enter starts.
    pub(super) fn initial_focus(&self, modal: &FocusHandle, cx: &App) -> FocusHandle {
        if self.pr.is_some() || self.branch_review.is_some() {
            modal.clone()
        } else {
            self.input_focus(cx)
        }
    }

    /// Whether validation lets the launch proceed.
    pub(super) fn validated(&self) -> bool {
        matches!(&self.validation, ValidationState::Done(reply) if reply.ok)
    }

    fn skill_source(&self, cx: &App) -> SkillSource {
        SkillSource {
            harness: self
                .pickers
                .read(cx)
                .resolved(cx)
                .harness
                .unwrap_or(self.fallback_harness),
            cwd: self.skill_root.clone(),
            device_id: (!self.device_id.is_empty()).then(|| self.device_id.clone()),
        }
    }

    /// Whether this dialog starts a code review (a PR review or a branch
    /// review, never fix-CI).
    fn is_code_review(&self) -> bool {
        self.branch_review.is_some()
            || self
                .pr
                .as_ref()
                .is_some_and(|pr| pr.action == PrReviewAction::CodeReview)
    }

    /// The named agent this review will run as: the Space's agent, when the
    /// picked harness runs agent definitions. The launcher's pickers carry it
    /// (see [`Pickers::set_launch_agent`]).
    pub(super) fn review_agent(&self, cx: &App) -> Option<String> {
        mast_proto::agent_option(&self.pickers.read(cx).resolved(cx).model_options)
            .map(str::to_owned)
    }

    /// The config Start sends: the picker's, review agent included.
    fn launch_config(&self, cx: &App) -> Option<mast_proto::ChatConfig> {
        self.pickers.read(cx).resolved(cx).chat_config()
    }

    /// Whether the agent picks are still the ones the role's resolved default
    /// seeded (false when nothing was seeded).
    fn prefill_unchanged(&self, cx: &App) -> bool {
        self.prefill.as_ref().is_some_and(|prefill| {
            let pickers = self.pickers.read(cx);
            let draft = pickers.draft();
            prefill.unchanged(draft.harness, draft.model.as_deref(), draft.reasoning, pickers.launch_context_window(cx))
        })
    }

    /// What a successful start hands to the composer's sticky picks: nothing
    /// while the seeded picks stand, only the changed ones after the user
    /// changed some, and everything for a dialog that was not prefilled.
    fn adoption(&self, cx: &App) -> super::start_chat_prefill::Adoption {
        use super::start_chat_prefill::Adoption;
        let Some(prefill) = self.prefill.as_ref() else { return Adoption::Everything };
        let pickers = self.pickers.read(cx);
        let draft = pickers.draft();
        prefill.adoption(draft.harness, draft.model.as_deref(), draft.reasoning, pickers.launch_context_window(cx))
    }

    pub(super) fn can_start(&self, cx: &App) -> bool {
        if self.branch_review.is_some() {
            return !self.starting && self.pickers.read(cx).resolved(cx).chat_config().is_some_and(|config| config.model.as_deref().is_some_and(|model| !model.trim().is_empty()));
        }
        if self.pr.is_some() {
            return !self.starting;
        }
        !self.starting
            && self.launch_blocker.is_none()
            && self.validated()
            && !self.input.read(cx).text().trim().is_empty()
    }
}

impl Shell {
    pub(super) fn start_chat_dialog(&mut self) -> Option<&mut StartChatDialog> {
        match self.work_outline_modal.as_mut() {
            Some(WorkOutlineModal::StartChat(dialog)) => Some(dialog),
            _ => None,
        }
    }

    /// Open Start Chat for a work item. Errors are short notices for the
    /// caller (unknown item, archived item, outline not loaded).
    pub(crate) fn open_start_chat(
        &mut self,
        space_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        self.open_start_chat_as(space_id, item_id, None, cx)
    }

    /// Open Start Chat for a project's Manager: the same dialog, whose Start
    /// creates the role's Chat. The placeholder row is the only caller, so
    /// a project whose Manager already has a Chat opens that Chat instead.
    pub(crate) fn open_start_manager(
        &mut self,
        space_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let snapshot = self.state.read(cx).work_outline(space_id).snapshot().cloned();
        let kind = snapshot.as_deref().map_or(mast_proto::StandingRoleKind::Manager, |snapshot| {
            project_top_role(snapshot, item_id)
        });
        let held = snapshot.as_deref().and_then(|snapshot| {
            snapshot.standing_role(kind, item_id).and_then(|role| role.current_chat_id.clone())
        });
        if let Some(chat_id) = held {
            self.open_chat(chat_id, cx);
            return Ok(());
        }
        self.open_start_chat_as(space_id, item_id, Some(kind), cx)
    }

    pub(super) fn open_start_chat_as(
        &mut self,
        space_id: &str,
        item_id: &str,
        standing_role: Option<mast_proto::StandingRoleKind>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let snapshot: Arc<WorkOutlineSnapshot> = self
            .state
            .read(cx)
            .work_outline(space_id)
            .snapshot()
            .cloned()
            .ok_or("This Space's outline is not loaded")?;
        let item = snapshot.item(item_id).ok_or("That work item is gone")?;
        if item.archived_at.is_some() {
            return Err("Restore the work item to start a Chat in it");
        }
        // With the Space's chats, a role whose holder chat is archived is not
        // a parent, as the engine sees it.
        let role_parent_chat_id = role_launch_parent(&snapshot, Some(&self.state.read(cx).chats), item, standing_role)?;
        let item_path = model::path_label(
            model::item_path(&snapshot, item_id)
                .iter()
                .map(|item| item.title.as_str()),
        );
        let resolved = snapshot.resolve_execution(&ExecutionScope::WorkItem {
            work_item_id: item_id.to_owned(),
        });
        let target = resolved
            .as_ref()
            .filter(|resolved| resolved.invalid_reason.is_none())
            .map(|resolved| launch::worktree_target(&resolved.configuration))
            .unwrap_or(WorktreeTarget::None);
        let device_id = resolved
            .as_ref()
            .map(|resolved| resolved.device_id.clone())
            .filter(|device| !device.is_empty())
            .or_else(|| {
                self.state
                    .read(cx)
                    .space_row(space_id)
                    .map(|space| space.device_id.clone())
            })
            .unwrap_or_default();
        let launch_blocker = {
            let state = self.state.read(cx);
            state
                .devices
                .iter()
                .find(|device| device.id == device_id)
                .filter(|device| !device.supports(mast_proto::capabilities::WORK_OUTLINE_LAUNCH_V1))
                .map(|device| {
                    format!(
                        "Update Mast on {} to start Chats from work items",
                        device.name
                    )
                })
                .or_else(|| {
                    // An older owner would drop the role and start a plain Chat.
                    state
                        .devices
                        .iter()
                        .find(|device| device.id == device_id)
                        .filter(|device| {
                            standing_role.is_some()
                                && !device.supports(mast_proto::capabilities::STANDING_ROLE_LAUNCH_V1)
                        })
                        .map(|device| {
                            format!("Update Mast on {} to start a project Manager", device.name)
                        })
                        .or_else(|| {
                            // An owner without Coordinators would refuse the launch.
                            state
                                .devices
                                .iter()
                                .find(|device| device.id == device_id)
                                .filter(|device| {
                                    standing_role == Some(mast_proto::StandingRoleKind::Coordinator)
                                        && !device.supports(mast_proto::capabilities::COORDINATOR_ROLE_V1)
                                })
                                .map(|device| format!("Update Mast on {} to start a Coordinator", device.name))
                        })
                })
        };
        let effective = snapshot.effective_instructions(item_id);
        let instructions_changed =
            launch::instructions_changed_since_last_launch(&snapshot, item_id);
        let composer_pickers = self.composer.read(cx).pickers().clone();
        let picker_device = Some(device_id.clone()).filter(|device| !device.is_empty());
        let pickers = cx.new(|cx| Pickers::new_chat_launcher(&composer_pickers, picker_device, cx));
        let mut prefill = super::start_chat_prefill::plan(&snapshot, item_id, standing_role);
        if let Some(prefill) = &mut prefill {
            pickers.update(cx, |pickers, cx| {
                pickers.seed_resolved(prefill.harness, prefill.model.clone(), prefill.reasoning, prefill.window, cx)
            });
            let draft = pickers.read(cx).draft();
            let (harness, model, reasoning) = (draft.harness, draft.model.clone(), draft.reasoning);
            prefill.record_initial(harness, model, reasoning);
        }
        let item_for_events = item_id.to_owned();
        let picker_events = cx.subscribe(
            &pickers,
            move |this: &mut Shell, _, _: &ReturnComposerFocus, cx| {
                if let Some(dialog) = this
                    .start_chat_dialog()
                    .filter(|dialog| dialog.item_id == item_for_events)
                {
                    dialog.focus_prompt_pending = true;
                    cx.notify();
                }
            },
        );
        // A harness pick re-points the prompt's `/` skills at that agent.
        let item_for_observe = item_id.to_owned();
        let picker_observe = cx.observe(&pickers, move |this: &mut Shell, _, cx| {
            let Some(dialog) = this
                .start_chat_dialog()
                .filter(|dialog| dialog.item_id == item_for_observe)
            else {
                return;
            };
            let skills = dialog.skills.clone();
            let source = dialog.skill_source(cx);
            skills.update(cx, |skills, cx| skills.set_source(source, cx));
            cx.notify();
        });
        let input = cx.new(|cx| {
            ComposerInput::new("What should the agent do?", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let skills = cx.new(|cx| {
            SkillCompletion::new(
                self.state.clone(),
                input.clone(),
                SkillInsertion::SlashCommand,
                cx,
            )
            .over_modal()
        });
        let skill_root = resolved
            .as_ref()
            .map(|resolved| resolved.configuration.execution_root.clone())
            .filter(|root| !root.is_empty())
            .or_else(|| {
                self.state
                    .read(cx)
                    .space_row(space_id)
                    .map(|space| space.path.clone())
            })
            .unwrap_or_default();
        let fallback_harness = self.skill_harness(cx);
        let worktree_name = cx.new(|cx| {
            ComposerInput::with_context(
                "Worktree name",
                crate::composer::PALETTE_SEARCH_CONTEXT,
                cx,
            )
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
        });
        let input_events = cx.subscribe(&input, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.submit_start_chat(cx);
            }
        });
        let describe = target.describe_path().map(str::to_owned);
        let device_id_for_accounts = device_id.clone();
        let dialog = StartChatDialog {
            space_id: space_id.to_owned(),
            item_id: item_id.to_owned(),
            item_path,
            standing_role,
            role_parent_chat_id,
            pr: None,
            branch_review: None,
            device_id,
            input,
            skills,
            skill_root,
            fallback_harness,
            worktree_name,
            pickers,
            focus_prompt_pending: false,
            account_choice: None,
            account_open: false,
            sign_in_status: Default::default(),
            sign_in_request_id: uuid::Uuid::new_v4(),
            resolved,
            target,
            worktrees: None,
            pick: WorktreePick::SpaceWorkspace,
            validation: ValidationState::Idle,
            #[cfg(feature = "snapshot")]
            preview_pinned: false,
            effective: effective.entries,
            instructions_changed,
            instructions_open: instructions_changed,
            review_defaults: None,
            merge_gate: false,
            review_model_seeded: false,
            prefill: prefill.clone(),
            use_review_space_defaults: false,
            launch_blocker,
            op: OperationSlot::default(),
            starting: false,
            attempt: 0,
            failure: None,
            rejected: None,
            _input_events: input_events,
            _picker_events: picker_events,
            _picker_observe: picker_observe,
        };
        let source = dialog.skill_source(cx);
        dialog
            .skills
            .update(cx, |skills, cx| skills.set_source(source, cx));
        self.begin_work_outline_modal(WorkOutlineModal::StartChat(dialog), cx);
        self.load_start_chat_sign_in_status(cx);
        // The chip reads the owning device's managed accounts.
        let account_device = Some(device_id_for_accounts).filter(|id| !id.is_empty());
        self.state.update(cx, |state, cx| {
            state.load_managed_accounts(account_device, cx)
        });
        self.validate_start_chat(cx);
        if let Some(path) = describe {
            self.describe_start_chat_target(path, cx);
        }
        Ok(())
    }

    /// [`Self::open_start_chat`], showing a failure as the sidebar notice.
    pub(crate) fn open_start_chat_or_notice(
        &mut self,
        space_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Err(notice) = self.open_start_chat(space_id, item_id, cx) {
            self.set_sidebar_error(notice);
            cx.notify();
        }
    }

    /// [`Self::open_start_chat_or_notice`] with `prompt` already in the
    /// dialog's input (the living-docs ledger's "Update in a chat").
    pub(crate) fn open_start_chat_with_prompt(
        &mut self,
        space_id: &str,
        item_id: &str,
        prompt: &str,
        cx: &mut Context<Self>,
    ) {
        // Fill the prompt only when this call opened the dialog: a failed open
        // leaves any other Start chat dialog untouched. Opening validated it.
        match self.open_start_chat(space_id, item_id, cx) {
            Ok(()) => {
                if let Some(dialog) = self.start_chat_dialog() {
                    let input = dialog.input.clone();
                    input.update(cx, |input, cx| input.set_text(prompt, cx));
                }
            }
            Err(notice) => {
                self.set_sidebar_error(notice);
                cx.notify();
            }
        }
    }

    /// [`Self::open_start_manager`], showing a failure as the sidebar notice.
    pub(crate) fn open_start_manager_or_notice(
        &mut self,
        space_id: &str,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Err(notice) = self.open_start_manager(space_id, item_id, cx) {
            self.set_sidebar_error(notice);
            cx.notify();
        }
    }

    /// Open Start Chat in PR mode (see [`StartChatDialog::pr`]): the agent
    /// picker starts from the composer's sticky new-chat defaults like the
    /// work-item dialog, on the device that owns the item's Space.
    pub(super) fn open_start_chat_for_pr(
        &mut self,
        reference: PrReference,
        action: PrReviewAction,
        item: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        self.open_start_chat_for_review(Some(PrLaunch { reference, action, item: item.clone() }), None, item, cx)
    }

    pub(crate) fn open_start_chat_for_branch_review(
        &mut self,
        space_id: String,
        item_id: Option<String>,
        target: mast_proto::ReviewTarget,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let item = Some((space_id, item_id.unwrap_or_default()));
        self.open_start_chat_for_review(None, Some(BranchLaunch { target }), item, cx)
    }

    fn open_start_chat_for_review(
        &mut self,
        pr: Option<PrLaunch>,
        branch_review: Option<BranchLaunch>,
        item: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let (space_id, item_id) = item.clone().unwrap_or_default();
        let item_path = item
            .as_ref()
            .and_then(|(space, item)| {
                let state = self.state.read(cx);
                let snapshot = state.work_outline(space).snapshot()?.clone();
                Some(model::path_label(
                    model::item_path(&snapshot, item)
                        .iter()
                        .map(|item| item.title.as_str()),
                ))
            })
            .unwrap_or_default();
        let device_id = self
            .state
            .read(cx)
            .space_row(&space_id)
            .map(|space| space.device_id.clone())
            .or_else(|| self.state.read(cx).effective_device_id())
            .unwrap_or_default();
        let composer_pickers = self.composer.read(cx).pickers().clone();
        let picker_device = Some(device_id.clone()).filter(|device| !device.is_empty());
        let pickers = cx.new(|cx| Pickers::new_chat_launcher(&composer_pickers, picker_device, cx));
        let picker_events = cx.subscribe(
            &pickers,
            move |this: &mut Shell, _, _: &ReturnComposerFocus, cx| {
                if let Some(dialog) = this.start_chat_dialog().filter(|dialog| dialog.pr.is_some() || dialog.branch_review.is_some()) {
                    dialog.focus_prompt_pending = true;
                    cx.notify();
                }
            },
        );
        let picker_observe = cx.observe(&pickers, |_, _, cx| cx.notify());
        // The prompt, skills and worktree inputs belong to the work-item
        // launch; PR mode never shows them.
        let input = cx.new(|cx| ComposerInput::new("", cx));
        let skills = cx.new(|cx| {
            SkillCompletion::new(
                self.state.clone(),
                input.clone(),
                SkillInsertion::SlashCommand,
                cx,
            )
            .over_modal()
        });
        let worktree_name = cx.new(|cx| {
            ComposerInput::with_context(
                "Worktree name",
                crate::composer::PALETTE_SEARCH_CONTEXT,
                cx,
            )
            .with_single_line()
        });
        let input_events = cx.subscribe(&input, |_, _, _, _| {});
        let code_review = branch_review.is_some()
            || pr.as_ref().is_some_and(|pr| pr.action == PrReviewAction::CodeReview);
        let review_defaults = code_review.then(|| {
            self.state
                .read(cx)
                .work_outline(&space_id)
                .snapshot()
                .and_then(|snapshot| snapshot.space_settings.pr_review_launch.clone())
                .map(|defaults| defaults.normalized())
                .unwrap_or_default()
        });
        let review_model_seeded = review_defaults.as_ref().is_some_and(|defaults| {
            pickers.update(cx, |pickers, cx| {
                pickers.set_launch_agent(defaults.agent.clone(), cx);
                seed_review_pick(pickers, defaults, false, cx)
            })
        });
        let use_review_space_defaults = code_review && space_id.is_empty();
        let dialog = StartChatDialog {
            space_id,
            item_id,
            item_path,
            standing_role: None,
            role_parent_chat_id: None,
            pr,
            branch_review,
            device_id: device_id.clone(),
            input,
            skills,
            skill_root: String::new(),
            fallback_harness: self.skill_harness(cx),
            worktree_name,
            pickers,
            focus_prompt_pending: false,
            account_choice: None,
            account_open: false,
            sign_in_status: Default::default(),
            sign_in_request_id: uuid::Uuid::new_v4(),
            resolved: None,
            target: WorktreeTarget::None,
            worktrees: None,
            pick: WorktreePick::SpaceWorkspace,
            validation: ValidationState::Idle,
            #[cfg(feature = "snapshot")]
            preview_pinned: false,
            effective: Vec::new(),
            instructions_changed: false,
            instructions_open: false,
            review_defaults,
            merge_gate: false,
            review_model_seeded,
            prefill: None,
            use_review_space_defaults,
            launch_blocker: None,
            op: OperationSlot::default(),
            starting: false,
            attempt: 0,
            failure: None,
            rejected: None,
            _input_events: input_events,
            _picker_events: picker_events,
            _picker_observe: picker_observe,
        };
        self.begin_work_outline_modal(WorkOutlineModal::StartChat(dialog), cx);
        self.load_start_chat_sign_in_status(cx);
        let account_device = Some(device_id).filter(|id| !id.is_empty());
        self.state.update(cx, |state, cx| state.load_managed_accounts(account_device, cx));
        Ok(())
    }

    /// Flip the merge-gate toggle; the Space's model for the new kind of
    /// review, when it sets one, replaces the model pick.
    pub(crate) fn toggle_start_chat_merge_gate(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        if dialog.review_defaults.is_none() || !dialog.is_code_review() || dialog.starting {
            return;
        }
        dialog.merge_gate = !dialog.merge_gate;
        dialog.failure = None;
        let merge_gate = dialog.merge_gate;
        if let Some(defaults) = dialog.review_defaults.clone() {
            dialog.review_model_seeded = dialog.pickers.clone().update(cx, |pickers, cx| {
                seed_review_pick(pickers, &defaults, merge_gate, cx)
            });
        }
        cx.notify();
    }

    fn toggle_pr_review_model_override(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.start_chat_dialog()
            && dialog.pr.is_some()
            && dialog.space_id.is_empty()
            && dialog.is_code_review()
            && !dialog.starting
        {
            dialog.use_review_space_defaults = !dialog.use_review_space_defaults;
            dialog.failure = None;
            cx.notify();
        }
    }

    fn submit_start_branch_review(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.start_chat_dialog() else { return; };
        if !dialog.can_start(cx) { return; }
        let Some(branch) = dialog.branch_review.clone() else { return; };
        let space_id = dialog.space_id.clone();
        let item_id = (!dialog.item_id.is_empty()).then(|| dialog.item_id.clone());
        let config = dialog.launch_config(cx);
        let account_id = config.as_ref().and_then(|config| crate::managed_accounts::launch_account_id(config.harness, dialog.account_choice.as_ref()));
        let pickers = dialog.pickers.clone();
        let adopt_picks = !dialog.review_model_seeded;
        let merge_gate = dialog.merge_gate;
        dialog.starting = true;
        dialog.failure = None;
        let params = self.branch_review_ops.assign(mast_proto::StartBranchReviewParams {
            space_id,
            work_item_id: item_id,
            target: branch.target.clone(),
            config,
            account_id,
            merge_gate,
            operation_id: String::new(),
            target_device_id: None,
        });
        let operation_id = params.operation_id.clone();
        let engine = self.state.read(cx).engine().cloned();
        #[cfg(test)]
        let script = self.branch_review_script.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            #[cfg(test)]
            let scripted = script.map(|script| serde_json::to_value(&params)
                .map_err(|error| error.to_string())
                .and_then(|value| script(&value))
                .and_then(|value| serde_json::from_value::<mast_proto::StartBranchReviewReply>(value).map_err(|error| error.to_string())));
            #[cfg(not(test))]
            let scripted: Option<Result<mast_proto::StartBranchReviewReply, String>> = None;
            let result = if let Some(result) = scripted { result } else { match engine {
                Some(engine) => crate::branch_review_launch::start(engine, params).await,
                None => Err("Engine not connected".to_owned()),
            }};
            this.update(cx, |this, cx| {
                if result.is_ok() {
                    this.branch_review_ops.complete(&operation_id);
                }
                let Some(dialog) = this.start_chat_dialog().filter(|dialog| {
                    dialog.branch_review.as_ref().is_some_and(|current| current.target == branch.target)
                }) else { return; };
                dialog.starting = false;
                match result {
                    Ok(reply) => {
                        this.branch_review_chats.insert(format!("{}\0{}", reply.space_id, branch.target.state_key()), reply.chat_id.clone());
                        this.invalidate_tracker_review();
                        if adopt_picks {
                            let picks = pickers.read(cx).new_chat_defaults().clone();
                            let composer_pickers = this.composer.read(cx).pickers().clone();
                            composer_pickers.update(cx, |composer, cx| composer.adopt_new_chat_picks(&picks, cx));
                        }
                        this.work_outline_modal = None;
                        this.work_outline_modal_focus_pending = false;
                        this.work_outline_prior_focus = None;
                        this.open_chat(reply.chat_id, cx);
                    }
                    Err(message) => dialog.failure = Some(LaunchFailure {
                        code: None, message, remediation: None, unknown_outcome: false,
                    }),
                }
                cx.notify();
            }).ok();
        }).detach();
    }

    /// Start in PR mode: `StartPrReview` with the dialog's agent pick, then
    /// open the new Chat. A refusal stays in the dialog.
    fn submit_start_pr_review(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        let Some(pr) = dialog.pr.clone() else {
            return;
        };
        if dialog.starting {
            return;
        }
        let config = if dialog.use_review_space_defaults {
            None
        } else {
            dialog.launch_config(cx)
        };
        let pickers = dialog.pickers.clone();
        let adopt_picks = !dialog.review_model_seeded && !dialog.use_review_space_defaults;
        let merge_gate = dialog.merge_gate;
        dialog.starting = true;
        dialog.failure = None;
        let key = (pr.reference.url(), pr.action);
        let task =
            self.launch_pr_review(pr.reference, pr.action, pr.item, config, merge_gate, cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let same = |dialog: &StartChatDialog| {
                    dialog
                        .pr
                        .as_ref()
                        .is_some_and(|pr| (pr.reference.url(), pr.action) == key)
                };
                let Some(dialog) = this.start_chat_dialog().filter(|d| same(d)) else {
                    return;
                };
                dialog.starting = false;
                match result {
                    Ok(_) => {
                        // A chat started with these picks: they become the
                        // composer's last-used new-chat selection, unless
                        // the Space's review defaults chose the model.
                        if adopt_picks {
                            let picks = pickers.read(cx).new_chat_defaults().clone();
                            let composer_pickers = this.composer.read(cx).pickers().clone();
                            composer_pickers.update(cx, |composer_pickers, cx| {
                                composer_pickers.adopt_new_chat_picks(&picks, cx)
                            });
                        }
                        this.work_outline_modal = None;
                        this.work_outline_modal_focus_pending = false;
                        this.work_outline_prior_focus = None;
                    }
                    Err(error) => {
                        dialog.failure = Some(LaunchFailure {
                            code: None,
                            message: crate::pr_review_launch::failure_text(&error),
                            remediation: None,
                            unknown_outcome: false,
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Preview only: the open dialog as it looks once the engine answered, with the
    /// target's worktrees listed and validation passed. The preview has no engine, so
    /// the real calls fail; the dialog is pinned so their replies are dropped.
    #[cfg(feature = "snapshot")]
    pub(crate) fn preview_start_chat_ready(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        dialog.preview_pinned = true;
        let root = dialog.target.describe_path().unwrap_or_default().to_owned();
        dialog.worktrees = Some(Ok(["dialogs-polish", "outline-rail"]
            .into_iter()
            .map(|name| ExecutionWorktreeIdentity {
                path: format!("{root}/.worktrees/{name}"),
                checkout_id: Some(format!("checkout:{name}")),
                branch: Some(format!("work/{name}")),
                head_sha: None,
                main: false,
                prunable: false,
                locked: false,
            })
            .collect()));
        dialog.validation = ValidationState::Done(mast_proto::ValidateExecutionConfigurationReply {
            ok: true,
            validated: None,
            errors: Vec::new(),
            resolved: dialog.resolved.clone(),
        });
        cx.notify();
    }

    /// Validate the item's configuration on its owning device (the engine
    /// forwards). Start stays disabled until it passes.
    pub(super) fn validate_start_chat(&mut self, cx: &mut Context<Self>) {
        let actions = self.state.read(cx).work_outline_actions();
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        let item_id = dialog.item_id.clone();
        dialog.validation = ValidationState::Running;
        let task = actions.validate_execution(ValidateExecutionConfigurationParams {
            scope: Some(ExecutionScope::WorkItem {
                work_item_id: item_id.clone(),
            }),
            ..Default::default()
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(dialog) = this.start_chat_dialog().filter(|d| d.item_id == item_id && !d.preview_pinned()) else {
                    return;
                };
                dialog.validation = match result {
                    Ok(reply) => ValidationState::Done(reply),
                    Err(error) => ValidationState::Failed(exec::execution_error_text(&error)),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Fetch the target repository's checkouts for the worktree choice. A
    /// root that is not a Git checkout simply offers no choice.
    fn describe_start_chat_target(&mut self, path: String, cx: &mut Context<Self>) {
        let (actions, local) = {
            let state = self.state.read(cx);
            (state.work_outline_actions(), state.local_device_id.clone())
        };
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        let item_id = dialog.item_id.clone();
        let target_device_id = Some(dialog.device_id.clone())
            .filter(|device| !device.is_empty() && local.as_deref() != Some(device.as_str()));
        let task = actions.describe_repository(mast_proto::DescribeExecutionRepositoryParams {
            path: path.clone(),
            target_device_id,
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(dialog) = this.start_chat_dialog().filter(|d| d.item_id == item_id && !d.preview_pinned()) else {
                    return;
                };
                match result {
                    Ok(identity) => {
                        let own = identity.repo_path.clone();
                        dialog.worktrees = Some(Ok(identity
                            .worktrees
                            .into_iter()
                            .filter(|checkout| {
                                checkout.checkout_id.is_some()
                                    && !checkout.prunable
                                    && checkout.path != own
                                    && checkout.path != path
                            })
                            .collect()));
                    }
                    Err(error) => {
                        if matches!(dialog.target, WorktreeTarget::Root { .. }) {
                            // Not a Git checkout: nothing to choose.
                            dialog.target = WorktreeTarget::None;
                        } else {
                            dialog.worktrees = Some(Err(exec::execution_error_text(&error)));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The harness the dialog's picker currently resolves (or the fallback).
    fn start_chat_harness(&self, cx: &App) -> Option<mast_proto::HarnessId> {
        let dialog = match self.work_outline_modal.as_ref() {
            Some(WorkOutlineModal::StartChat(dialog)) => dialog,
            _ => return None,
        };
        Some(
            dialog
                .pickers
                .read(cx)
                .resolved(cx)
                .harness
                .unwrap_or(dialog.fallback_harness),
        )
    }

    fn load_start_chat_sign_in_status(&mut self, cx: &mut Context<Self>) {
        let Some((device, item, request_id)) = self.start_chat_dialog().map(|d| { d.sign_in_request_id = uuid::Uuid::new_v4(); (d.device_id.clone(), d.item_id.clone(), d.sign_in_request_id) }) else { return; };
        let rpc = self.state.read(cx).accounts_rpc((!device.is_empty()).then_some(device.as_str()));
        cx.spawn(async move |this, cx| {
            for harness in [mast_proto::HarnessId::ClaudeCode, mast_proto::HarnessId::Codex] {
                let result = rpc.call(methods::LOCAL_AGENT_SIGN_IN_STATUS, serde_json::json!({"harness": harness})).await;
                this.update(cx, |this, cx| {
                    if let Some(dialog) = this.start_chat_dialog().filter(|d| d.item_id == item && d.device_id == device && d.sign_in_request_id == request_id) {
                        dialog.sign_in_status.insert(harness, (result.ok().and_then(|v| v.as_str().map(str::to_owned)).as_deref() == Some("signed_out"), std::time::Instant::now()));
                        cx.notify();
                    }
                }).ok();
            }
        }).detach();
    }

    fn start_chat_sign_in(&mut self, cx: &mut Context<Self>) {
        let Some((harness, device, account, snapshot)) = self.start_chat_sign_in_selection(cx) else { return; };
        if let Some(dialog) = self.start_chat_dialog() { dialog.sign_in_request_id = uuid::Uuid::new_v4(); dialog.sign_in_status.clear(); }
        self.open_settings(SettingsSection::Agents, cx);
        if self.accounts_page.is_none() {
            let state = self.state.clone();
            self.accounts_page = Some(cx.new(|cx| AccountsPage::new(state, cx)));
        }
        let label = account.as_ref().and_then(|id| snapshot.accounts.iter().find(|a| &a.id == id)).map(|a| a.label.clone());
        self.accounts_page.as_ref().unwrap().update(cx, |page, cx| page.sign_in_for_chat(device, harness, account, label, snapshot, cx));
    }

    fn start_chat_sign_in_selection(&self, cx: &App) -> Option<(mast_proto::HarnessId, String, Option<String>, mast_proto::ManagedAccountsSnapshot)> {
        let Some(WorkOutlineModal::StartChat(dialog)) = self.work_outline_modal.as_ref() else { return None; };
        let harness = dialog.pickers.read(cx).resolved(cx).harness.unwrap_or(dialog.fallback_harness);
        if !crate::managed_accounts::supports_accounts(harness) { return None; }
        let loaded = self.state.read(cx).managed_accounts_for((!dialog.device_id.is_empty()).then_some(dialog.device_id.as_str())).cloned();
        if loaded.is_none() && !dialog.space_id.is_empty() { return None; }
        let snapshot = loaded.unwrap_or_default();
        let account = match &dialog.account_choice {
            Some(choice) => choice.clone(),
            None => crate::managed_accounts::project_account(&snapshot, &dialog.space_id, harness).map(|a| a.id.clone()),
        };
        let signed_out = match &account {
            Some(id) => snapshot.accounts.iter().find(|a| &a.id == id && a.harness == harness).is_some_and(|a| !a.signed_in),
            None => dialog.sign_in_status.get(&harness).is_some_and(|(signed_out, at)| *signed_out && at.elapsed() < std::time::Duration::from_secs(30)),
        };
        signed_out.then(|| (harness, dialog.device_id.clone(), account, snapshot))
    }

    pub(super) fn toggle_start_chat_account(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.start_chat_dialog() {
            dialog.account_open = !dialog.account_open;
            cx.notify();
        }
    }

    /// Choose the account for this one chat (`None` = Default login).
    pub(super) fn set_start_chat_account(
        &mut self,
        account_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(harness) = self.start_chat_harness(cx) else {
            return;
        };
        let Some((space_id, device_id)) = self
            .start_chat_dialog()
            .map(|d| (d.space_id.clone(), d.device_id.clone()))
        else {
            return;
        };
        let choice = crate::managed_accounts::start_chat_choice(
            self.state
                .read(cx)
                .managed_accounts_for((!device_id.is_empty()).then_some(device_id.as_str())),
            &space_id,
            harness,
            account_id,
        );
        if let Some(dialog) = self.start_chat_dialog() {
            dialog.account_choice = choice;
            dialog.account_open = false;
            cx.notify();
        }
    }

    pub(super) fn set_start_chat_pick(&mut self, pick: WorktreePick, cx: &mut Context<Self>) {
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        if pick == WorktreePick::CreateNew && dialog.worktree_name.read(cx).text().is_empty() {
            let name = crate::workspace_chip::worktree_name(dialog.input.read(cx).text());
            dialog
                .worktree_name
                .update(cx, |input, cx| input.set_text(name, cx));
        }
        if let Some(dialog) = self.start_chat_dialog() {
            dialog.pick = pick;
        }
        cx.notify();
    }

    /// Escape while the dialog's picker is open closes the picker only.
    pub(super) fn close_start_chat_picker(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(pickers) = self.start_chat_dialog().map(|d| d.pickers.clone()) else {
            return false;
        };
        pickers.update(cx, |pickers, cx| pickers.close_open_popover(cx))
    }

    /// The dialog's open picker (palette/shortcut forwarding).
    pub(super) fn start_chat_pickers(&mut self) -> Option<Entity<Pickers>> {
        self.start_chat_dialog()
            .map(|dialog| dialog.pickers.clone())
    }

    /// Tab / Shift+Tab walk prompt → model chip → approval chip (cycling).
    /// Keys inside the open picker, the worktree name, or an open `/` list
    /// are left alone.
    pub(super) fn start_chat_tab(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        let modal_focus = self.work_outline_modal_focus.clone();
        // PR mode has no prompt box to press Enter in: Enter on the dialog
        // itself, or ⌘↩ from a chip, starts.
        if event.keystroke.key == "enter"
            && !modifiers.shift
            && !modifiers.alt
            && !modifiers.control
            && self.start_chat_dialog().is_some_and(|dialog| {
                (dialog.pr.is_some() || dialog.branch_review.is_some())
                    && !dialog.pickers.read(cx).is_open()
                    && (modifiers.platform || modal_focus.is_focused(window))
            })
        {
            self.submit_start_chat(cx);
            cx.stop_propagation();
            return;
        }
        if event.keystroke.key != "tab" || modifiers.control || modifiers.alt || modifiers.platform
        {
            return;
        }
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        if dialog.use_review_space_defaults || dialog.skills.read(cx).is_open() {
            return;
        }
        let pickers = dialog.pickers.read(cx);
        if pickers.is_open() {
            return;
        }
        let order = [
            dialog.initial_focus(&modal_focus, cx),
            pickers.model_chip_focus().clone(),
            pickers.approval_chip_focus().clone(),
        ];
        let Some(current) = order.iter().position(|handle| handle.is_focused(window)) else {
            return;
        };
        let next = if modifiers.shift {
            (current + order.len() - 1) % order.len()
        } else {
            (current + 1) % order.len()
        };
        window.focus(&order[next], cx);
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn toggle_start_chat_instructions(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.start_chat_dialog() {
            dialog.instructions_open = !dialog.instructions_open;
            cx.notify();
        }
    }

    /// Start (explicit): `CreateChatForWorkItem`, then open the new Chat.
    pub(super) fn submit_start_chat(&mut self, cx: &mut Context<Self>) {
        if self.start_chat_dialog().is_some_and(|dialog| dialog.branch_review.is_some()) {
            return self.submit_start_branch_review(cx);
        }
        if self
            .start_chat_dialog()
            .is_some_and(|dialog| dialog.pr.is_some())
        {
            return self.submit_start_pr_review(cx);
        }
        let actions = self.state.read(cx).work_outline_actions();
        let Some(dialog) = self.start_chat_dialog() else {
            return;
        };
        if dialog.starting {
            return;
        }
        let text = dialog.input.read(cx).text().trim().to_owned();
        let blocked = if text.is_empty() {
            Some("Write what the agent should do".to_owned())
        } else if let Some(blocker) = dialog.launch_blocker.clone() {
            Some(blocker)
        } else if !dialog.validated() {
            Some(match &dialog.validation {
                ValidationState::Running | ValidationState::Idle => {
                    "Wait for validation to finish".to_owned()
                }
                _ => "Fix the execution configuration first (see above)".to_owned(),
            })
        } else {
            None
        };
        if let Some(message) = blocked {
            dialog.failure = Some(LaunchFailure {
                code: None,
                message,
                remediation: None,
                unknown_outcome: false,
            });
            cx.notify();
            return;
        }
        let name = dialog.worktree_name.read(cx).text().to_owned();
        let worktree_choice = match launch::worktree_choice(&dialog.pick, &name) {
            Ok(choice) => choice,
            Err(message) => {
                dialog.failure = Some(LaunchFailure {
                    code: None,
                    message,
                    remediation: None,
                    unknown_outcome: false,
                });
                cx.notify();
                return;
            }
        };
        // Built exactly as the composer builds a new chat's `createChat`
        // config (concrete harness, model, reasoning, options, approval).
        let config = dialog.pickers.read(cx).resolved(cx).chat_config();
        let account_id = config.as_ref().and_then(|config| {
            crate::managed_accounts::launch_account_id(
                config.harness,
                dialog.account_choice.as_ref(),
            )
        });
        let pickers = dialog.pickers.clone();
        // A seeded default is not the user's pick: it never becomes the
        // composer's sticky selection unless they changed it.
        let adoption = dialog.adoption(cx);
        let mut params = CreateChatForWorkItemParams {
            work_item_id: dialog.item_id.clone(),
            initial_prompt: WorkItemPrompt {
                text,
                attachments: Vec::new(),
            },
            config,
            execution_override: None,
            worktree_choice,
            operation_id: String::new(),
            parent_chat_id: dialog.role_parent_chat_id.clone(),
            target_device_id: None,
            account_id,
            standing_role: dialog.standing_role,
            launch_role: None,
        };
        // Same inputs → same operation id (a retry completes the same start).
        let inputs = serde_json::to_string(&params).unwrap_or_default();
        params.operation_id = dialog.op.id_for(&inputs);
        dialog.starting = true;
        dialog.failure = None;
        let attempt = NEXT_START_ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        dialog.attempt = attempt;
        let task = actions.create_chat_for_work_item(params);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(dialog) = this.start_chat_dialog().filter(|d| d.attempt == attempt) else {
                    return;
                };
                dialog.starting = false;
                if result.is_ok() && adoption != super::start_chat_prefill::Adoption::Nothing {
                    // A chat started with these picks: what the user chose
                    // becomes the composer's last-used new-chat selection. A
                    // seeded default the user left alone does not.
                    let launcher_picks = pickers.read(cx).new_chat_defaults().clone();
                    let harness = pickers.read(cx).resolved(cx).harness;
                    let composer_pickers = this.composer.read(cx).pickers().clone();
                    composer_pickers.update(cx, |composer_pickers, cx| {
                        let picks = match adoption {
                            super::start_chat_prefill::Adoption::Changed(changed) => composer_pickers
                                .new_chat_defaults()
                                .adopting(&launcher_picks, harness, changed),
                            _ => launcher_picks,
                        };
                        composer_pickers.adopt_new_chat_picks(&picks, cx)
                    });
                }
                let Some(dialog) = this.start_chat_dialog().filter(|d| d.attempt == attempt) else {
                    return;
                };
                match result {
                    Ok(reply) if reply.state == WorkItemLaunchState::Rejected => {
                        dialog.rejected = Some((
                            reply.chat_id,
                            reply
                                .detail
                                .unwrap_or_else(|| "The host rejected the first Turn".into()),
                        ));
                        cx.notify();
                    }
                    Ok(reply) => {
                        this.work_outline_modal = None;
                        this.work_outline_modal_focus_pending = false;
                        this.work_outline_prior_focus = None;
                        this.open_chat(reply.chat_id, cx);
                    }
                    Err(error) => {
                        dialog.failure = Some(launch::launch_failure(&error));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Open the Chat the host created even though its first Turn was
    /// rejected (it is never deleted).
    pub(super) fn open_rejected_start_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self
            .start_chat_dialog()
            .and_then(|dialog| dialog.rejected.as_ref().map(|(id, _)| id.clone()))
        else {
            return;
        };
        self.work_outline_modal = None;
        self.work_outline_modal_focus_pending = false;
        self.work_outline_prior_focus = None;
        self.open_chat(chat_id, cx);
    }
}

/// The shared persistent, copyable error card, tagged for tests.
fn error_card(
    selector: &'static str,
    theme: &Theme,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
) -> gpui::Div {
    div()
        .debug_selector(move || selector.into())
        .w_full()
        .child(crate::error_notice::ErrorNotice::new(
            selector, theme, title, detail,
        ))
}

fn device_name(shell: &Shell, device_id: &str, cx: &App) -> String {
    shell
        .state
        .read(cx)
        .devices
        .iter()
        .find(|device| device.id == device_id)
        .map(|device| device.name.clone())
        .unwrap_or_else(|| device_id.to_owned())
}

/// Start Chat's account chip: the account this chat will use (the project's
/// default unless overridden) and, opened, the choices for this one chat.
/// `None` when the agent has no accounts to choose from.
fn start_chat_account_chip(
    dialog: &StartChatDialog,
    shell: &Shell,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> Option<gpui::Div> {
    let harness = dialog
        .pickers
        .read(cx)
        .resolved(cx)
        .harness
        .unwrap_or(dialog.fallback_harness);
    let device = (!dialog.device_id.is_empty()).then_some(dialog.device_id.as_str());
    let chip = crate::managed_accounts::start_chat_chip(
        shell.state.read(cx).managed_accounts_for(device),
        &dialog.space_id,
        harness,
        dialog.account_choice.as_ref(),
    )?;
    let label = format!(
        "{} account: {}{}",
        crate::managed_accounts::harness_name(harness),
        chip.label,
        if chip.overridden { " (this chat)" } else { "" }
    );
    let mut col = div()
        .debug_selector(|| "start-chat-account".into())
        .mt(px(6.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            crate::components::shell_parts::start_chat_account_toggle(theme, dialog.account_open, label)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_start_chat_account(cx))),
        );
    if dialog.account_open {
        for (ix, entry) in chip.entries.into_iter().enumerate() {
            let id: SharedString = format!("start-chat-account-{ix}").into();
            let selector = id.to_string();
            let account_id = entry.account_id.clone();
            let selected = entry.selected;
            col =
                col.child(
                    popover::menu_row(theme, selected, id.clone())
                        .id(id)
                        .debug_selector(move || selector.clone())
                        .role(gpui::Role::RadioButton)
                        .aria_label(entry.label.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_start_chat_account(account_id.clone(), cx)
                        }))
                        .child(icon(icons::CHECK).size(px(14.0)).flex_none().text_color(
                            if selected {
                                theme.text
                            } else {
                                gpui::transparent_black()
                            },
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(match &entry.detail {
                                    Some(detail) => format!("{} \u{b7} {detail}", entry.label),
                                    None => entry.label.clone(),
                                })),
                        ),
                );
        }
    }
    Some(col)
}

/// The Start Chat card.
/// The Start Chat body's height budget in a `viewport_height` window: the
/// window minus the card chrome (title, item path, buttons, scrim margin),
/// never below the original 440px.
fn start_chat_body_max_height(viewport_height: f32) -> f32 {
    (viewport_height - 200.0).max(440.0)
}

pub(super) fn start_chat_card(
    dialog: &StartChatDialog,
    shell: &Shell,
    viewport_width: f32,
    viewport_height: f32,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let can_start = dialog.can_start(cx);
    if let Some(pr) = &dialog.pr {
        return pr_start_chat_card(dialog, pr, can_start, viewport_height, theme, cx);
    }
    if let Some(branch) = &dialog.branch_review {
        return branch_start_chat_card(dialog, branch, shell, can_start, theme, cx);
    }
    use crate::components::dialog_parts as parts;
    // Agent: the composer's own model chip (harness/model/traits popover)
    // and Ask/Auto chip, hosted in launcher mode.
    let agents = div()
        .debug_selector(|| "start-chat-agent".into())
        .flex()
        .flex_row()
        .items_center()
        .child(dialog.pickers.clone());
    let model_source = dialog.prefill.as_ref().map(|prefill| {
        let text = if dialog.prefill_unchanged(cx) { prefill.label.clone() } else { "Chosen here".to_owned() };
        let text = if parts::shows_detail(theme) { format!("Launch settings: {text}") } else { text };
        parts::dialog_hint(theme, "start-chat-model-source", text)
    });
    let account_chip = start_chat_account_chip(dialog, shell, theme, cx);
    let sign_in_harness = shell.start_chat_sign_in_selection(cx).map(|selection| selection.0);
    let sign_in_notice = sign_in_harness.map(|harness| {
        let name = if harness == mast_proto::HarnessId::ClaudeCode { "Claude Code" } else { "Codex" };
        div().debug_selector(|| "start-chat-sign-in-notice".into()).mt(px(6.0)).flex().items_center().gap(px(8.0))
            .child(note("start-chat-sign-in-message", format!("{name} isn't signed in"), theme.warning))
            .child(popover::btn_ghost(theme, "Sign in…", "start-chat-sign-in")
                .id("start-chat-sign-in").debug_selector(|| "start-chat-sign-in".into())
                .on_click(cx.listener(|this, _, _, cx| this.start_chat_sign_in(cx))))
    });

    // Where it runs + validation.
    let mut execution = div().flex().flex_col().gap(px(2.0));
    match &dialog.resolved {
        Some(resolved) => {
            execution = execution.child(note(
                "start-chat-execution",
                launch::execution_summary(resolved),
                theme.text,
            ));
        }
        None => {
            execution = execution.child(note(
                "start-chat-execution",
                "The Space is not available",
                theme.warning,
            ));
        }
    }
    match &dialog.validation {
        ValidationState::Idle | ValidationState::Running => {
            execution = execution.child(note(
                "start-chat-validation-running",
                "Validating on the owning device\u{2026}",
                theme.text_muted,
            ));
        }
        ValidationState::Failed(message) => {
            execution = execution.child(error_card(
                "start-chat-validation-failed",
                theme,
                "Couldn't validate this Chat's setup",
                message.clone(),
            ));
        }
        ValidationState::Done(reply) => {
            let (selector, text, color): (&'static str, String, gpui::Hsla) =
                match exec::validation_headline(reply) {
                    ValidationHeadline::Ready => {
                        ("start-chat-validation-ready", "Ready".into(), theme.success)
                    }
                    ValidationHeadline::DeviceOffline { device_id } => (
                        "start-chat-validation-device-offline",
                        format!(
                            "{} is offline \u{2014} Mast will not start this Chat elsewhere",
                            device_name(shell, &device_id, cx)
                        ),
                        theme.warning,
                    ),
                    ValidationHeadline::HostUnsupported { device_id } => (
                        "start-chat-validation-host-unsupported",
                        format!(
                            "{} runs a Mast that can\u{2019}t validate execution",
                            device_name(shell, &device_id, cx)
                        ),
                        theme.warning,
                    ),
                    ValidationHeadline::Blocked { count } => (
                        "start-chat-validation-blocked",
                        format!(
                            "Blocked \u{b7} {count} problem{}",
                            if count == 1 { "" } else { "s" }
                        ),
                        theme.danger,
                    ),
                };
            execution = execution.child(note(selector, text, color));
            for (ix, issue) in exec::validation_issues(reply).into_iter().enumerate() {
                execution = execution.child(
                    crate::components::shell_parts::start_chat_validation_issue(theme, ix, issue.message, issue.remediation),
                );
            }
            if !reply.ok {
                execution = execution.child(
                    div().child(
                        popover::btn_ghost(theme, "Validate again", "start-chat-revalidate")
                            .id("start-chat-revalidate")
                            .debug_selector(|| "start-chat-revalidate".into())
                            .on_click(cx.listener(|this, _, _, cx| this.validate_start_chat(cx))),
                    ),
                );
            }
        }
    }

    // Worktree choice (only when the configuration pins none, and only when
    // the target repository's checkout is the execution root).
    let worktree_unavailable = match &dialog.target {
        WorktreeTarget::Unavailable { reason } => Some(note(
            "start-chat-worktree-unavailable",
            reason.clone(),
            theme.text_muted,
        )),
        _ => None,
    };
    let worktree =
        (!matches!(
            dialog.target,
            WorktreeTarget::None | WorktreeTarget::Unavailable { .. }
        ))
        .then(|| {
            // One line per launch choice: new worktree first, then the
            // existing checkouts, then the Space folder. Paths are dropped in Compact.
            let show_paths = parts::shows_optional(theme);
            let option = |id: SharedString,
                          label: String,
                          detail: Option<String>,
                          pick: WorktreePick,
                          cx: &mut Context<Shell>| {
                let selected = dialog.pick == pick;
                let selector = id.to_string();
                parts::dialog_radio(theme, id, selected, label, detail.filter(|_| show_paths).map(SharedString::from))
                    .debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_start_chat_pick(pick.clone(), cx)))
            };
            let workspace_path = dialog.target.describe_path().unwrap_or_default().to_owned();
            let mut list = div()
                .debug_selector(|| "start-chat-worktree".into())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(option("start-chat-worktree-new".into(), "New worktree".into(), None, WorktreePick::CreateNew, cx));
            match &dialog.worktrees {
                None => {
                    list = list.child(note("start-chat-worktree-loading", "Loading worktrees\u{2026}", theme.text_muted));
                }
                Some(Err(message)) => {
                    list = list.child(error_card("start-chat-worktree-error", theme, "Couldn't list worktrees", message.clone()));
                }
                Some(Ok(worktrees)) => {
                    for (ix, checkout) in worktrees.iter().enumerate() {
                        let Some(id) = checkout.checkout_id.clone() else {
                            continue;
                        };
                        list = list.child(option(
                            format!("start-chat-worktree-existing-{ix}").into(),
                            exec::path_name(&checkout.path).to_string(),
                            Some(exec::ref_label(checkout.branch.as_deref(), checkout.head_sha.as_deref()).to_string()),
                            WorktreePick::Existing { worktree_id: id, worktree_path: checkout.path.clone() },
                            cx,
                        ));
                    }
                }
            }
            list.child(option(
                "start-chat-worktree-workspace".into(),
                parts::label_for(theme, "Space folder, no worktree", "Space folder").into(),
                Some(workspace_path),
                WorktreePick::SpaceWorkspace,
                cx,
            ))
        });

    // Effective Instructions.
    let count = dialog.effective.len();
    let instructions = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            crate::components::shell_parts::start_chat_instructions_toggle(
                theme,
                dialog.instructions_open,
                SharedString::from(if parts::shows_detail(theme) {
                    format!("Instructions delivered with it: {count}")
                } else {
                    format!("Instructions: {count}")
                }),
            )
            .mt(px(2.0))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_start_chat_instructions(cx))),
        )
        .when(dialog.instructions_changed, |el| {
            el.child(note(
                "start-chat-instructions-changed",
                "Instructions changed since this item\u{2019}s last launch",
                theme.warning,
            ))
        })
        .when(dialog.instructions_open, |el| {
            el.child(
                div()
                    .debug_selector(|| "start-chat-instructions".into())
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .when(count == 0, |el| {
                        el.child(note(
                            "start-chat-instructions-none",
                            "No Work Outline instructions apply",
                            theme.text_faint,
                        ))
                    })
                    .children(dialog.effective.iter().map(|entry| {
                        crate::components::shell_parts::start_chat_instruction(theme, entry.order, &entry.scope_title, entry.inherited, &entry.text)
                    })),
            )
        });

    let failure = dialog.failure.clone().map(|failure| {
        div()
            .debug_selector(|| "start-chat-failure".into())
            .mt(px(8.0))
            .flex()
            .flex_col()
            .child(error_card(
                "start-chat-failure-message",
                theme,
                failure.message,
                failure.remediation.unwrap_or_default(),
            ))
    });
    let rejected = dialog.rejected.clone().map(|(_, detail)| {
        div()
            .debug_selector(|| "start-chat-rejected".into())
            .mt(px(8.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(error_card(
                "start-chat-rejected-detail",
                theme,
                "The Chat was created but its first Turn was rejected",
                detail,
            ))
            .child(
                div().child(
                    popover::btn_ghost(theme, "Open Chat", "start-chat-open-rejected")
                        .id("start-chat-open-rejected")
                        .debug_selector(|| "start-chat-open-rejected".into())
                        .on_click(cx.listener(|this, _, _, cx| this.open_rejected_start_chat(cx))),
                ),
            )
    });

    let start_label = if dialog.starting {
        "Starting\u{2026}"
    } else if dialog.failure.is_some() || dialog.rejected.is_some() {
        "Retry"
    } else if sign_in_harness.is_some() {
        "Start anyway"
    } else {
        "Start Chat"
    };
    let (item_title, parent_path) = split_item_path(&dialog.item_path);
    // Without an item path there is nothing to name, so the header drops "in" and the chip.
    let role = match dialog.standing_role {
        Some(mast_proto::StandingRoleKind::Coordinator) => "Start Coordinator",
        Some(mast_proto::StandingRoleKind::Lead) => "Start Lead",
        Some(_) => "Start Manager",
        None => "Start chat",
    };
    let header_title = if item_title.is_empty() {
        SharedString::from(role)
    } else {
        SharedString::from(format!("{role} in"))
    };
    let header = parts::dialog_header(theme, header_title)
        .when(!item_title.is_empty(), |header| {
            header.child(parts::dialog_header_chip(theme, item_title, true).debug_selector(|| "start-chat-item-chip".into()))
        })
        .child(div().flex_1())
        .when(parts::shows_optional(theme), |header| {
            header.child(parts::dialog_header_path(theme, parent_path).debug_selector(|| "start-chat-item".into()))
        });

    let prompt = parts::dialog_field_block(theme)
        .child(parts::dialog_label(theme, "Prompt", None))
        // Auto-grows with the prompt (the input owns the cap and scrolls
        // past it); no height cap here, which would clip.
        .child(
            crate::components::shell_parts::start_chat_prompt(theme)
                .mt_0()
                .child(dialog.input.clone())
                .child(dialog.skills.clone()),
        )
        .child(instructions);
    let agent = parts::dialog_field_block(theme)
        .child(parts::dialog_label(theme, "Agent", None))
        .child(agents)
        .when_some(model_source, |el, note| el.child(note))
        .when_some(sign_in_notice, |el, notice| el.child(notice));
    let runs_in = parts::dialog_field_block(theme)
        .child(parts::dialog_label(theme, "Runs in", None))
        .child(execution);
    let place = match worktree {
        Some(worktree) => {
            let name = (dialog.pick == WorktreePick::CreateNew).then(|| {
                parts::dialog_field_block(theme)
                    .child(parts::dialog_label(theme, "Worktree name", None))
                    .child(parts::dialog_input(theme, dialog.worktree_name.clone().into_any_element(), gpui::Focusable::focus_handle(&dialog.worktree_name, cx).is_focused(window)))
            });
            parts::dialog_grid(vec![
                parts::dialog_field_block(theme)
                    .child(parts::dialog_label(theme, "Where it runs", None))
                    .child(worktree)
                    .into_any_element(),
                div().flex().flex_col().children(name).child(runs_in).into_any_element(),
            ])
        }
        None => div().flex().flex_col().children(worktree_unavailable.map(|unavailable| {
            parts::dialog_field_block(theme).child(parts::dialog_label(theme, "Where it runs", None)).child(unavailable)
        })).child(runs_in),
    };

    let body = parts::dialog_body_band(theme, "start-chat-body")
        .children(crate::components::help_card(
            "start-chat",
            "Start a chat on this item",
            "The agent and settings come from the item's launch defaults. The item's instructions travel with your prompt, and the chat runs where you choose below.",
            theme,
            cx,
        ))
        .child(prompt)
        .child(agent)
        .child(place)
        .when_some(dialog.launch_blocker.clone(), |el, blocker| el.child(note("start-chat-blocker", blocker, theme.warning).mt(px(8.0))))
        .when_some(failure, |el, failure| el.child(failure))
        .when_some(rejected, |el, rejected| el.child(rejected));

    let footer = parts::dialog_footer(theme)
        .items_end()
        .child(div().min_w_0().flex_1().children(account_chip.map(|chip| chip.mt_0())))
        .child(
            popover::btn_ghost(theme, "Cancel", "start-chat-cancel")
                .id("start-chat-cancel")
                .debug_selector(|| "start-chat-cancel".into())
                .flex()
                .items_center()
                .children(parts::dialog_key(theme, "escape"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.resolve_work_outline_modal(false, window, cx);
                })),
        )
        .child(
            popover::btn_primary(theme, start_label)
                .id("start-chat-start")
                .debug_selector(|| "start-chat-start".into())
                .flex()
                .items_center()
                .children(parts::dialog_key(theme, "mod-enter"))
                .when(!can_start, |el| el.opacity(0.5))
                .on_click(cx.listener(|this, _, _, cx| this.submit_start_chat(cx))),
        );

    parts::dialog_frame(theme, parts::DialogWidth::Wide, viewport_width)
        .max_h(px((viewport_height - 32.0).max(240.0)))
        .flex()
        .flex_col()
        .debug_selector(|| "start-chat".into())
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
            this.start_chat_tab(event, window, cx)
        }))
        .child(header)
        .child(body)
        .child(footer)
        .into_any_element()
}

/// The item's own title and the path above it, from a " \u{203a} " joined path.
fn split_item_path(path: &str) -> (String, String) {
    match path.rsplit_once(" \u{203a} ") {
        Some((parents, title)) => (title.to_owned(), parents.to_owned()),
        None => (path.to_owned(), String::new()),
    }
}

/// Point a review launcher at the Space's review harness and its model for
/// this kind of review. Whether anything was seeded: a seeded pick is the
/// Space's, so a start does not make it the composer's sticky pick.
fn seed_review_pick(
    pickers: &mut Pickers,
    defaults: &mast_proto::PrReviewLaunchDefaults,
    merge_gate: bool,
    cx: &mut Context<Pickers>,
) -> bool {
    let model = defaults.model_for(merge_gate).map(str::to_owned);
    if defaults.harness.is_none() && defaults.draft_model.is_none() && defaults.gate_model.is_none() {
        return false;
    }
    pickers.seed_launch_model(defaults.harness_or_default(), model, cx);
    true
}

/// Code reviews on a host that runs review agents: the merge-gate toggle and
/// the named agent the review runs as.
fn review_launch_rows(
    dialog: &StartChatDialog,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> Option<gpui::Div> {
    if dialog.review_defaults.is_none() || !dialog.is_code_review() {
        return None;
    }
    let on = dialog.merge_gate;
    let toggle = div()
        .mt(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            crate::components::toggle_switch(theme, on)
                .id("start-chat-merge-gate")
                .debug_selector(|| "start-chat-merge-gate".into())
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| this.toggle_start_chat_merge_gate(cx))),
        )
        .child(note(
            "start-chat-merge-gate-label",
            "Merge gate review",
            theme.text,
        ));
    let agent = dialog.review_agent(cx).map(|agent| {
        note(
            "start-chat-review-agent",
            format!("Runs as the agent `{agent}`."),
            theme.text_faint,
        )
        .mt(px(2.0))
    });
    Some(
        div()
            .flex()
            .flex_col()
            .child(toggle)
            .when_some(agent, |el, agent| el.child(agent)),
    )
}

/// The PR-mode Start Chat card: what will run (the review prompt, the PR
/// link, where the host checks the branch out) is shown as a summary; the
/// agent picker is the work-item dialog's own.
fn branch_start_chat_card(
    dialog: &StartChatDialog,
    branch: &BranchLaunch,
    shell: &Shell,
    can_start: bool,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let (label, range) = match &branch.target {
        mast_proto::ReviewTarget::Branch { branch, base_ref, head_sha, .. } => (
            branch.clone().unwrap_or_else(|| head_sha.clone()),
            format!("{} → {}", base_ref.as_deref().unwrap_or("base"), head_sha),
        ),
        _ => ("Committed work".to_owned(), String::new()),
    };
    let failure = dialog.failure.clone().map(|failure| error_card(
        "start-chat-failure-message", theme, crate::chat_type_view::REVIEW_FAILURE_TITLE, failure.message,
    ));
    popover::dialog_card(theme)
        .w(px(520.0))
        .debug_selector(|| "start-chat".into())
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| this.start_chat_tab(event, window, cx)))
        .child(popover::dialog_title(theme, "Review this work"))
        .child(note("start-chat-branch", label, theme.text))
        .child(note("start-chat-branch-range", range, theme.text_muted))
        .child(section_label("Agent", theme))
        .child(dialog.pickers.clone())
        .when_some(review_launch_rows(dialog, theme, cx), |el, rows| el.child(rows))
        .when_some(start_chat_account_chip(dialog, shell, theme, cx), |el, chip| el.child(chip))
        .when_some(failure, |el, failure| el.child(failure))
        .child(div().mt(px(16.0)).flex().justify_end().gap(px(8.0))
            .child(popover::btn_ghost(theme, "Cancel", "start-chat-cancel")
                .id("start-chat-cancel")
                .on_click(cx.listener(|this, _, window, cx| { this.resolve_work_outline_modal(false, window, cx); })))
            .child(popover::btn_primary(theme, if dialog.starting { "Starting…" } else { "Start Chat" })
                .id("start-chat-start").debug_selector(|| "start-chat-start".into())
                .when(!can_start, |el| el.opacity(0.5))
                .on_click(cx.listener(|this, _, _, cx| this.submit_start_chat(cx))))
        ).into_any_element()
}

fn pr_start_chat_card(
    dialog: &StartChatDialog,
    pr: &PrLaunch,
    can_start: bool,
    viewport_height: f32,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let url = pr.reference.url();
    let label = format!(
        "{}/{}#{}",
        pr.reference.owner, pr.reference.name, pr.reference.number
    );
    let title = match pr.action {
        PrReviewAction::CodeReview => "Review PR",
        PrReviewAction::FixCi => "Fix CI",
    };
    let header = if dialog.item_path.is_empty() {
        label.clone()
    } else {
        format!("{label} \u{b7} {}", dialog.item_path)
    };
    let monospace_line = |selector: &'static str, text: String| {
        crate::components::shell_parts::start_chat_readout(theme, selector, text)
    };
    let agents = div()
        .debug_selector(|| "start-chat-agent".into())
        .mt(px(4.0))
        .flex()
        .flex_row()
        .items_center()
        .child(dialog.pickers.clone());
    let model_source = (dialog.is_code_review() && dialog.space_id.is_empty()).then(|| {
        let label = if dialog.use_review_space_defaults {
            "Choose model"
        } else {
            "Use Space defaults"
        };
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(dialog.use_review_space_defaults, |row| {
                row.child(note("start-chat-space-review-model", "Space defaults", theme.text))
            })
            .child(
                popover::btn_ghost(theme, label, "start-chat-review-model-override")
                    .id("start-chat-review-model-override")
                    .debug_selector(|| "start-chat-review-model-override".into())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_pr_review_model_override(cx)
                    })),
            )
    });
    let review_rows = review_launch_rows(dialog, theme, cx);
    let failure = dialog.failure.clone().map(|failure| {
        div()
            .debug_selector(|| "start-chat-failure".into())
            .mt(px(8.0))
            .flex()
            .flex_col()
            .child(error_card(
                "start-chat-failure-message",
                theme,
                crate::chat_type_view::REVIEW_FAILURE_TITLE,
                failure.message,
            ))
    });
    let start_label = if dialog.starting {
        "Starting\u{2026}"
    } else if dialog.failure.is_some() {
        "Retry"
    } else {
        "Start Chat"
    };
    popover::dialog_card(theme)
        .w(px(520.0))
        .debug_selector(|| "start-chat".into())
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
            this.start_chat_tab(event, window, cx)
        }))
        .child(popover::dialog_title(theme, title))
        .child(note("start-chat-item", header, theme.text_muted))
        .child(
            div()
                .id("start-chat-body")
                .max_h(px(start_chat_body_max_height(viewport_height)))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .child(section_label("Prompt", theme))
                .child(div().mt(px(4.0)).child(monospace_line(
                    "start-chat-pr-prompt",
                    crate::pr_review_launch::prompt_preview(pr.action, &url),
                )))
                .child(
                    note(
                        "start-chat-pr-prompt-note",
                        "The selected Space's prompt is added when the Chat starts.",
                        theme.text_faint,
                    )
                    .mt(px(2.0)),
                )
                .child(section_label("Linked to", theme))
                .child(note("start-chat-pr-link", url, theme.text).mt(px(2.0)))
                .child(section_label("Agent", theme))
                .when(!dialog.use_review_space_defaults, |el| el.child(agents))
                .when_some(model_source, |el, source| el.child(source))
                .when_some(review_rows, |el, rows| el.child(rows))
                .child(section_label("Runs in", theme))
                .child(
                    note(
                        "start-chat-pr-root",
                        crate::pr_review_launch::RUNS_IN,
                        theme.text,
                    )
                    .mt(px(2.0)),
                )
                .when_some(failure, |el, failure| el.child(failure)),
        )
        .child(
            div()
                .mt(px(16.0))
                .flex()
                .justify_end()
                .gap(px(8.0))
                .child(
                    popover::btn_ghost(theme, "Cancel", "start-chat-cancel")
                        .id("start-chat-cancel")
                        .debug_selector(|| "start-chat-cancel".into())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.resolve_work_outline_modal(false, window, cx);
                        })),
                )
                .child(
                    popover::btn_primary(theme, start_label)
                        .id("start-chat-start")
                        .debug_selector(|| "start-chat-start".into())
                        .when(!can_start, |el| el.opacity(0.5))
                        .on_click(cx.listener(|this, _, _, cx| this.submit_start_chat(cx))),
                ),
        )
        .into_any_element()
}

/// A project's top role: its Coordinator in Coordinator mode, else its Manager.
pub(crate) fn project_top_role(snapshot: &WorkOutlineSnapshot, item_id: &str) -> mast_proto::StandingRoleKind {
    match snapshot.item(item_id) {
        Some(item) if item.is_project
            && item.effective_coordination(snapshot) == mast_proto::ProjectCoordination::Coordinator =>
        {
            mast_proto::StandingRoleKind::Coordinator
        }
        _ => mast_proto::StandingRoleKind::Manager,
    }
}

/// The gate for starting a project's top role, shared by the Outline's
/// placeholder row and Start Chat: a held role only opens its chat; otherwise
/// [`role_launch_parent`] decides, with the engine's checks.
pub(crate) fn check_project_role_start(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Result<(), &'static str> {
    let item = snapshot.item(item_id).ok_or("That work item is gone")?;
    let kind = project_top_role(snapshot, item_id);
    if snapshot.standing_role(kind, item_id).is_some_and(|role| role.current_chat_id.is_some()) {
        return Ok(());
    }
    role_launch_parent(snapshot, None, item, Some(kind)).map(|_| ())
}

/// The checks a role start makes before its dialog opens, and the chat of the
/// role an item role starts under. A project's role is its Manager; an item's
/// is a Lead or a Coordinator, under the nearest live Manager or Lead above it,
/// or a Reviewer or Verifier, under the nearest live Manager, Lead or
/// Coordinator on or above it. `chats`, when known, rule out a role whose
/// holder chat is archived.
pub(super) fn role_launch_parent(
    snapshot: &WorkOutlineSnapshot,
    chats: Option<&[mast_proto::Chat]>,
    item: &mast_proto::WorkItemView,
    standing_role: Option<mast_proto::StandingRoleKind>,
) -> Result<Option<String>, &'static str> {
    use mast_proto::StandingRoleKind as Kind;
    match standing_role {
        None => Ok(None),
        Some(Kind::Manager) => {
            if !item.is_project {
                return Err("Only a project has a Manager");
            }
            // The engine's gate: only an explicit Off or Coordinator mode
            // refuses; a project with no saved mode may start its Manager.
            if matches!(
                item.coordination,
                Some(mast_proto::ProjectCoordination::Off | mast_proto::ProjectCoordination::Coordinator)
            ) {
                return Err("Choose Manager in the project's Coordination settings first");
            }
            Ok(None)
        }
        // In Coordinator mode the project's Coordinator is its top role.
        Some(Kind::Coordinator)
            if item.is_project
                && item.effective_coordination(snapshot) == mast_proto::ProjectCoordination::Coordinator =>
        {
            Ok(None)
        }
        Some(Kind::Lead | Kind::Coordinator) => {
            if item.is_project {
                return Err("A project's role is its Manager or, in Coordinator mode, its Coordinator; set item roles on items inside it");
            }
            crate::work_outline::set_role::nearest_live_role(snapshot, chats, &item.id)
                .map(|parent| Some(parent.chat_id))
                .ok_or("A running Manager or Lead above this item must exist first")
        }
        Some(Kind::Reviewer | Kind::Verifier) => {
            if item.is_project {
                return Err("A Reviewer or Verifier is set on an item inside a project");
            }
            crate::work_outline::set_role::nearest_check_parent(snapshot, chats, &item.id)
                .map(|parent| Some(parent.chat_id))
                .ok_or("A running Manager, Lead or Coordinator on or above this item must exist first")
        }
        Some(_) => Err("That role can't be started from a work item"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_outline::WorkOutlineActions;
    use crate::work_outline::execution::fixture as execution_fixture;
    use crate::work_outline::store::fixture_ids::*;
    use std::sync::Mutex;

    type Calls = Arc<Mutex<Vec<(String, serde_json::Value)>>>;
    type Reply = Arc<
        Mutex<
            Box<
                dyn FnMut(&serde_json::Value) -> Result<serde_json::Value, mast_rpc::RpcError>
                    + Send,
            >,
        >,
    >;

    fn test_shell<'a>(
        cx: &'a mut gpui::TestAppContext,
        dir: &std::path::Path,
    ) -> (Entity<Shell>, &'a mut gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::default());
            crate::app_menus::init(cx);
        });
        let data_dir = dir.to_path_buf();
        cx.add_window_view(move |_, cx| {
            let state = cx.new(|_| AppState::new());
            state.update(cx, |state, _| {
                state.connection = crate::state::ConnectionStatus::Ready;
                state.workspace_scope = Some(WorkspaceScope::Local);
                state.auth = Some(mast_proto::AuthState::SignedOut);
            });
            Shell::new(
                state,
                EngineBootConfig {
                    data_dir: data_dir.clone(),
                    ipc_port: 0,
                    edge_url: "http://127.0.0.1:1".into(),
                    edge_token: None,
                    org_id: None,
                    workos_client_id: None,
                    default_harness: mast_proto::HarnessId::Mock,
                },
                cx,
            )
        })
    }

    fn validated_ok() -> serde_json::Value {
        serde_json::to_value(execution_fixture::launch_validated()).unwrap()
    }

    fn identity(path: &str) -> serde_json::Value {
        serde_json::json!({
            "repoId": "repo:alpha", "repoFingerprint": "root", "repoPath": path,
            "checkoutId": "checkout:alpha", "mainCheckout": true,
            "worktrees": [
                {"path": path, "checkoutId": "checkout:alpha", "branch": "main", "main": true},
                {"path": format!("{path}/.worktrees/fix"), "checkoutId": "checkout:fix",
                 "branch": "fix", "main": false},
                {"path": "/gone", "prunable": true},
            ],
        })
    }

    /// Seed Space `s1` (owned by device `d`, which advertises the launch
    /// capability unless `capable` is false) with `snapshot`; validation
    /// answers `validate`, Describe answers [`identity`], and
    /// `CreateChatForWorkItem` answers `create`.
    fn seed(
        shell: &Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        snapshot: WorkOutlineSnapshot,
        capable: bool,
        validate: serde_json::Value,
        create: Reply,
    ) -> Calls {
        let calls: Calls = Arc::default();
        let sink = calls.clone();
        let actions = WorkOutlineActions::scripted(Arc::new(move |method, params| {
            sink.lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            match method {
                mast_rpc::methods::VALIDATE_EXECUTION_CONFIGURATION => Ok(validate.clone()),
                mast_rpc::methods::DESCRIBE_EXECUTION_REPOSITORY => {
                    Ok(identity(params["path"].as_str().unwrap_or_default()))
                }
                mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM => (create.lock().unwrap())(&params),
                mast_rpc::methods::LIST_COMMANDS => Ok(serde_json::json!([
                    {"name": "code-review", "description": "Review a diff"},
                    {"name": "open-pr", "description": "Open a PR"},
                    {"name": "compact", "description": "Compact the conversation"},
                ])),
                _ => Ok(serde_json::json!({})),
            }
        }));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.spaces = vec![
                    serde_json::from_value(serde_json::json!({
                        "id": "s1", "deviceId": "d", "path": "/work/alpha",
                        "createdAt": "2026-01-01T00:00:00Z"
                    }))
                    .unwrap(),
                ];
                state.chats = [CHAT_API, CHAT_AUTH, CHAT_UI]
                    .iter()
                    .map(|id| {
                        serde_json::from_value(serde_json::json!({
                            "id": id, "deviceId": "d", "archived": false,
                            "createdAt": "2026-01-01T00:00:00Z", "spaceId": "s1",
                            "title": format!("Chat {id}"),
                        }))
                        .unwrap()
                    })
                    .collect();
                let capabilities: Vec<&str> = if capable {
                    vec![
                        mast_proto::capabilities::WORK_OUTLINE_LAUNCH_V1,
                        mast_proto::capabilities::STANDING_ROLE_LAUNCH_V1,
                        mast_proto::capabilities::COORDINATOR_ROLE_V1,
                    ]
                } else {
                    Vec::new()
                };
                state.devices = vec![
                    serde_json::from_value(serde_json::json!({
                        "id": "d", "name": "Studio", "platform": "macos",
                        "lastSeenAt": null, "capabilities": capabilities,
                    }))
                    .unwrap(),
                ];
                state.set_work_outline_visible(vec!["s1".into()]);
                // A re-seed with the same content is not a change.
                state.apply_work_outline_frame("s1", snapshot);
                state.work_outline_actions_override = Some(actions);
            })
        });
        calls
    }

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear();
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
    }

    #[gpui::test]
    fn fresh_profile_shows_space_onboarding(cx: &mut gpui::TestAppContext) {
        if !crate::first_run_test::isolated("shell::start_chat_ui::tests::fresh_profile_shows_space_onboarding") { return; }
        let dir = tempfile::Builder::new().prefix("mast-first-run-").tempdir().unwrap();
        let settings = crate::settings::UiSettings::load_for_startup(dir.path());
        assert!(!settings.compact_single_chat);
        assert_eq!(settings.team_tab_visibility, crate::settings::TeamTabVisibility::Auto);
        assert_eq!(settings.admin_grant_duration, crate::admin::DurationChoice::FourHours);
        assert!(!settings.sound_enabled && !settings.sound_completion_enabled && !settings.sound_input_enabled && !settings.sound_attention_enabled);
        assert!(settings.notifications_enabled && settings.notifications_background_only);
        assert!(!settings.live_app_icon && !settings.show_menu_bar_item);
        cx.update(|cx| crate::settings::init(settings, dir.path(), cx));
        let (shell, cx) = test_shell(cx, dir.path());
        draw(cx);
        shell.read_with(cx, |shell, cx| {
            let state = shell.state.read(cx);
            assert!(state.spaces.is_empty());
            assert!(state.selected_space.is_none());
            assert!(state.selected_chat.is_none());
        });
        for selector in ["Add a Space to get started", "A Space is a folder on one of your devices.", "onboarding-add-space"] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
    }

    fn calls_to(calls: &Calls, method: &str) -> Vec<serde_json::Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    fn launched(chat: &'static str) -> Reply {
        Arc::new(Mutex::new(Box::new(move |_: &serde_json::Value| {
            Ok(serde_json::json!({
                "chatId": chat, "messageId": "m", "commandId": "k",
                "executionRoot": "/work/alpha", "state": "queued",
            }))
        })))
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let at = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is drawn"))
            .center();
        cx.simulate_click(at, gpui::Modifiers::default());
        draw(cx);
    }

    /// Click a target once its bounds stop moving. The new-thread dock slides
    /// on wall-clock time, which the test clock cannot advance, so a click at
    /// bounds measured before the slide ends lands on empty space.
    fn click_when_settled(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let mut last = None;
        let mut steady = 0;
        for _ in 0..200 {
            draw(cx);
            let now = cx.debug_bounds(selector);
            steady = if now.is_some() && now == last { steady + 1 } else { 0 };
            if steady >= 3 {
                break;
            }
            last = now;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(steady >= 3, "{selector} was never drawn at a steady position");
        click(cx, selector);
    }

    fn set_prompt(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, text: &str) {
        shell.update(cx, |shell, cx| {
            let input = shell.start_chat_dialog().unwrap().input.clone();
            input.update(cx, |input, cx| input.set_text(text, cx));
        });
    }

    /// Validation runs on open; the worktree choice lists the target
    /// repository's live checkouts; Start sends the prompt and the choice,
    /// retries an unknown outcome with the SAME operation id, then opens the
    /// new Chat.
    #[gpui::test]
    fn start_chat_offers_worktrees_and_retries_with_one_operation_id(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        // The first four attempts (one call with its transport retries) fail
        // in transport; the user's retry succeeds.
        let attempts = Arc::new(Mutex::new(0usize));
        let counter = attempts.clone();
        let create: Reply = Arc::new(Mutex::new(Box::new(move |_: &serde_json::Value| {
            let mut n = counter.lock().unwrap();
            *n += 1;
            if *n <= crate::work_outline::actions::MAX_ATTEMPTS as usize {
                Err(mast_rpc::RpcError::Closed)
            } else {
                Ok(serde_json::json!({
                    "chatId": "chat-new", "messageId": "m", "commandId": "k",
                    "executionRoot": "/work/alpha", "state": "queued",
                }))
            }
        })));
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            create,
        );
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat").is_some());
        assert!(cx.debug_bounds("start-chat-validation-ready").is_some());
        let validate = calls_to(&calls, mast_rpc::methods::VALIDATE_EXECUTION_CONFIGURATION);
        assert_eq!(
            validate[0],
            serde_json::json!({
                "scope": {"type": "workItem", "workItemId": HOUSEKEEPING},
                "hostCapabilities": {"additionalDirectories": false},
            })
        );
        // Housekeeping runs in the implicit Space folder: its repository's
        // checkouts are offered (prunable and the folder itself excluded).
        let describe = calls_to(&calls, mast_rpc::methods::DESCRIBE_EXECUTION_REPOSITORY);
        assert_eq!(describe[0]["path"], "/work/alpha");
        assert_eq!(describe[0]["targetDeviceId"], "d");
        assert!(cx.debug_bounds("start-chat-worktree-workspace").is_some());
        assert!(cx.debug_bounds("start-chat-worktree-existing-0").is_some());
        assert!(cx.debug_bounds("start-chat-worktree-existing-1").is_none());
        assert!(cx.debug_bounds("start-chat-worktree-new").is_some());

        // Empty prompt: nothing is sent.
        click(cx, "start-chat-start");
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());
        assert!(cx.debug_bounds("start-chat-failure").is_some());

        set_prompt(&shell, cx, "Tidy the build scripts");
        click(cx, "start-chat-worktree-existing-0");
        click(cx, "start-chat-start");
        assert!(
            cx.debug_bounds("start-chat-failure-message").is_some(),
            "unknown outcome"
        );
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("the dialog stays open");
            };
            assert!(dialog.failure.as_ref().unwrap().unknown_outcome);
        });
        click(cx, "start-chat-start");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(
            creates.len(),
            crate::work_outline::actions::MAX_ATTEMPTS as usize + 1
        );
        let op = creates[0]["operationId"].clone();
        assert!(
            creates.iter().all(|c| c["operationId"] == op),
            "one operation id"
        );
        assert_eq!(creates[0]["workItemId"], HOUSEKEEPING);
        assert_eq!(
            creates[0]["initialPrompt"]["text"],
            "Tidy the build scripts"
        );
        assert_eq!(
            creates[0]["worktreeChoice"],
            serde_json::json!({
                "type": "useExisting", "worktreeId": "checkout:fix",
                "worktreePath": "/work/alpha/.worktrees/fix",
            })
        );
        assert!(
            creates[0].get("targetDeviceId").is_none(),
            "the engine forwards"
        );
        shell.read_with(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none());
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("chat-new")
            );
        });
    }

    fn project_snapshot() -> WorkOutlineSnapshot {
        let mut snapshot = execution_fixture::snapshot("s1");
        let item = snapshot
            .items
            .iter_mut()
            .find(|item| item.id == HOUSEKEEPING)
            .unwrap();
        item.is_project = true;
        item.coordination = Some(mast_proto::ProjectCoordination::Manager { delegate: true });
        snapshot
    }

    fn set_starting(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, starting: bool) {
        shell.update(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &mut shell.work_outline_modal else {
                panic!("the dialog is open");
            };
            dialog.starting = starting;
        });
    }

    /// The Manager's first message sends one role launch. A press while a
    /// start is in flight sends nothing, and an unknown outcome retries with
    /// the SAME operation id and role, so duplicates cannot create two chats.
    #[gpui::test]
    fn manager_start_sends_one_role_launch_and_retries_with_one_operation_id(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let attempts = Arc::new(Mutex::new(0usize));
        let counter = attempts.clone();
        let create: Reply = Arc::new(Mutex::new(Box::new(move |_: &serde_json::Value| {
            let mut n = counter.lock().unwrap();
            *n += 1;
            if *n <= crate::work_outline::actions::MAX_ATTEMPTS as usize {
                Err(mast_rpc::RpcError::Closed)
            } else {
                Ok(serde_json::json!({
                    "chatId": "chat-manager", "messageId": "m", "commandId": "k",
                    "executionRoot": "/work/alpha", "state": "queued",
                }))
            }
        })));
        let calls = seed(&shell, cx, project_snapshot(), true, validated_ok(), create);
        shell
            .update(cx, |shell, cx| shell.open_start_manager("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat").is_some());
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("the dialog is open");
            };
            assert_eq!(dialog.standing_role, Some(mast_proto::StandingRoleKind::Manager));
        });

        set_prompt(&shell, cx, "Plan the launch");
        // A second press while the first start is in flight is dropped.
        set_starting(&shell, cx, true);
        click(cx, "start-chat-start");
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());
        set_starting(&shell, cx, false);

        click(cx, "start-chat-start");
        assert!(cx.debug_bounds("start-chat-failure-message").is_some(), "unknown outcome");
        click(cx, "start-chat-start");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), crate::work_outline::actions::MAX_ATTEMPTS as usize + 1);
        assert!(
            creates.iter().all(|c| c["operationId"] == creates[0]["operationId"]
                && c["standingRole"] == "manager"
                && c["workItemId"] == HOUSEKEEPING),
            "one operation id, always the Manager role on the project"
        );
        shell.read_with(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none());
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some("chat-manager"));
        });
    }

    /// An owner that predates role launches would drop the role and start a
    /// plain chat, so Start refuses before sending anything.
    #[gpui::test]
    fn manager_start_is_blocked_on_an_owner_without_role_launches(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(&shell, cx, project_snapshot(), true, validated_ok(), launched("chat-x"));
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.devices = vec![
                    serde_json::from_value(serde_json::json!({
                        "id": "d", "name": "Studio", "platform": "macos", "lastSeenAt": null,
                        "capabilities": [mast_proto::capabilities::WORK_OUTLINE_LAUNCH_V1],
                    }))
                    .unwrap(),
                ];
            })
        });
        shell
            .update(cx, |shell, cx| shell.open_start_manager("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        set_prompt(&shell, cx, "Plan the launch");
        click(cx, "start-chat-start");
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());
        assert!(cx.debug_bounds("start-chat-failure").is_some());
    }

    /// A3's item "Set Lead…" / "Set Coordinator…" start the engine's item
    /// roles: a Lead or a Coordinator launched under the nearest live Manager,
    /// whose chat goes as the parent. Without one, or on a project, the start
    /// is refused before the dialog opens.
    #[gpui::test]
    fn item_role_start_sends_the_role_and_its_parent_role_chat(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
        let no_manager = snapshot.clone();
        snapshot.standing_roles.push(mast_proto::StandingRole {
            id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, LAUNCH),
            role: mast_proto::StandingRoleKind::Manager,
            scope_item_id: LAUNCH.into(),
            current_chat_id: Some(CHAT_API.into()),
            chain: vec![CHAT_API.into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        });
        let item = |snapshot: &WorkOutlineSnapshot, id: &str| snapshot.item(id).unwrap().clone();
        for kind in [mast_proto::StandingRoleKind::Lead, mast_proto::StandingRoleKind::Coordinator] {
            assert_eq!(role_launch_parent(&snapshot, None, &item(&snapshot, API), Some(kind)), Ok(Some(CHAT_API.to_owned())));
            assert!(role_launch_parent(&snapshot, None, &item(&snapshot, LAUNCH), Some(kind)).is_err());
            assert_eq!(
                role_launch_parent(&no_manager, None, &item(&no_manager, API), Some(kind)),
                Err("A running Manager or Lead above this item must exist first")
            );
        }
        // A Reviewer or Verifier starts under the nearest live role on or above its item.
        for kind in [mast_proto::StandingRoleKind::Reviewer, mast_proto::StandingRoleKind::Verifier] {
            assert_eq!(role_launch_parent(&snapshot, None, &item(&snapshot, API), Some(kind)), Ok(Some(CHAT_API.to_owned())));
            assert!(role_launch_parent(&snapshot, None, &item(&snapshot, LAUNCH), Some(kind)).is_err());
            assert!(role_launch_parent(&no_manager, None, &item(&no_manager, API), Some(kind)).is_err());
        }
        assert_eq!(
            role_launch_parent(&snapshot, None, &item(&snapshot, API), Some(mast_proto::StandingRoleKind::Manager)),
            Err("Only a project has a Manager")
        );

        let calls = seed(&shell, cx, snapshot, true, validated_ok(), launched("chat-coordinator"));
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat_as("s1", API, Some(mast_proto::StandingRoleKind::Coordinator), cx)
            })
            .unwrap();
        draw(cx);
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("the dialog is open");
            };
            assert_eq!(dialog.role_parent_chat_id.as_deref(), Some(CHAT_API));
        });
        set_prompt(&shell, cx, "Land the API");
        click(cx, "start-chat-start");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["standingRole"], "coordinator");
        assert_eq!(creates[0]["parentChatId"], CHAT_API);
        assert_eq!(creates[0]["workItemId"], API);
    }

    /// The Manager gate matches the engine's: only an explicit Off or
    /// Coordinator mode refuses; a project with no saved mode may start one.
    #[test]
    fn a_manager_start_is_refused_only_by_an_explicit_mode() {
        use mast_proto::{ProjectCoordination, StandingRoleKind as Kind};
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
        for (mode, ok) in [
            (None, true),
            (Some(ProjectCoordination::Manager { delegate: true }), true),
            (Some(ProjectCoordination::Off), false),
            (Some(ProjectCoordination::Coordinator), false),
        ] {
            snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().coordination = mode;
            let item = snapshot.item(LAUNCH).unwrap().clone();
            assert_eq!(role_launch_parent(&snapshot, None, &item, Some(Kind::Manager)).is_ok(), ok, "{mode:?}");
        }
    }

    /// The Outline's placeholder and Start Chat share one gate: only an
    /// explicit Off refuses a vacant top role, Coordinator mode starts the
    /// Coordinator, and a held role always opens.
    #[test]
    fn the_project_role_start_gate_matches_the_engine() {
        use mast_proto::ProjectCoordination;
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
        for (mode, ok) in [
            (None, true),
            (Some(ProjectCoordination::Manager { delegate: false }), true),
            (Some(ProjectCoordination::Coordinator), true),
            (Some(ProjectCoordination::Off), false),
        ] {
            snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().coordination = mode;
            assert_eq!(check_project_role_start(&snapshot, LAUNCH).is_ok(), ok, "{mode:?}");
        }
        // Off, but a Manager still holds the role: the start opens its chat.
        snapshot.standing_roles.push(mast_proto::StandingRole {
            id: format!("manager:{LAUNCH}"),
            role: mast_proto::StandingRoleKind::Manager,
            scope_item_id: LAUNCH.into(),
            current_chat_id: Some("held".into()),
            chain: vec!["held".into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        });
        assert_eq!(check_project_role_start(&snapshot, LAUNCH), Ok(()));
        assert!(check_project_role_start(&snapshot, "gone").is_err());
    }

    /// A project in Coordinator mode starts its Coordinator as its top role,
    /// with no parent; in Manager or Off mode a Coordinator on it is refused.
    #[test]
    fn a_project_in_coordinator_mode_starts_its_coordinator_without_a_parent() {
        use mast_proto::{ProjectCoordination, StandingRoleKind as Kind};
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
        for (mode, coordinator_ok, top) in [
            (ProjectCoordination::Coordinator, true, Kind::Coordinator),
            (ProjectCoordination::Manager { delegate: false }, false, Kind::Manager),
            (ProjectCoordination::Off, false, Kind::Manager),
        ] {
            snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().coordination = Some(mode);
            let item = snapshot.item(LAUNCH).unwrap().clone();
            let started = role_launch_parent(&snapshot, None, &item, Some(Kind::Coordinator));
            assert_eq!(started.is_ok(), coordinator_ok, "{mode:?}");
            if coordinator_ok {
                assert_eq!(started, Ok(None), "the project's Coordinator reports to no role");
            }
            assert!(role_launch_parent(&snapshot, None, &item, Some(Kind::Lead)).is_err(), "{mode:?}");
            assert_eq!(project_top_role(&snapshot, LAUNCH), top, "{mode:?}");
        }
    }

    /// "Set Lead…" on an item hands over to Start Chat as the engine's
    /// Lead under the project's Manager; "Use an existing chat" needs a pick
    /// before it submits.
    #[gpui::test]
    fn set_role_dialog_starts_an_item_manager_as_a_lead(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
        snapshot.standing_roles.push(mast_proto::StandingRole {
            id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, LAUNCH),
            role: mast_proto::StandingRoleKind::Manager,
            scope_item_id: LAUNCH.into(),
            current_chat_id: Some(CHAT_API.into()),
            chain: vec![CHAT_API.into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        });
        let _calls = seed(&shell, cx, snapshot, true, validated_ok(), launched("chat-lead"));
        shell.update(cx, |shell, cx| {
            shell.open_set_role("s1", API, crate::work_outline::set_role::RoleChoice::Lead, cx)
        });
        draw(cx);
        assert!(cx.debug_bounds("set-role-dialog").is_some());
        click(cx, "set-role-mode-existing");
        draw(cx);
        click(cx, "set-role-submit");
        assert!(matches!(shell.read_with(cx, |shell, _| shell.work_outline_modal.as_ref().map(|m| matches!(m, WorkOutlineModal::SetRole(_)))), Some(true)));
        click(cx, "set-role-mode-new");
        click(cx, "set-role-submit");
        draw(cx);
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("Start Chat replaced the Set role dialog");
            };
            assert_eq!(dialog.standing_role, Some(mast_proto::StandingRoleKind::Lead));
            assert_eq!(dialog.role_parent_chat_id.as_deref(), Some(CHAT_API));
        });
    }

    /// "Use an existing chat" offers the Space's ordinary chats, never the
    /// role holder, and sends `AdoptManagerChat` with the item role; a host
    /// refusal keeps the dialog open with the reason.
    #[gpui::test]
    fn set_role_dialog_adopts_an_existing_chat_into_the_item_role(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.items.iter_mut().find(|item| item.id == LAUNCH).unwrap().is_project = true;
        snapshot.standing_roles.push(mast_proto::StandingRole {
            id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, LAUNCH),
            role: mast_proto::StandingRoleKind::Manager,
            scope_item_id: LAUNCH.into(),
            current_chat_id: Some(CHAT_API.into()),
            chain: vec![CHAT_API.into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        });
        let calls = seed(&shell, cx, snapshot, true, validated_ok(), launched("unused"));
        shell.update(cx, |shell, cx| {
            shell.open_set_role("s1", API, crate::work_outline::set_role::RoleChoice::Coordinator, cx)
        });
        draw(cx);
        click(cx, "set-role-mode-existing");
        draw(cx);
        assert!(cx.debug_bounds(format!("set-role-adopt:{CHAT_API}").leak()).is_none(), "the Manager is not offered");
        let pick: &'static str = format!("set-role-adopt:{CHAT_AUTH}").leak();
        click(cx, pick);
        click(cx, "set-role-submit");
        draw(cx);
        let adopts = calls_to(&calls, mast_rpc::methods::ADOPT_MANAGER_CHAT);
        assert_eq!(adopts.len(), 1);
        assert_eq!(adopts[0]["role"], "coordinator");
        assert_eq!(adopts[0]["chatId"], CHAT_AUTH);
        assert_eq!(adopts[0]["projectItemId"], API);
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());
        // The scripted host answers with no role: the dialog stays, with an error.
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::SetRole(dialog)) = &shell.work_outline_modal else {
                panic!("the dialog stays open on a refusal");
            };
            assert!(!dialog.is_submitting());
        });
    }

    /// Once the role has a chat, its row opens that chat: no dialog, no
    /// launch. A plain item has no Manager to start.
    #[gpui::test]
    fn manager_row_opens_the_existing_chat_and_refuses_a_plain_item(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = project_snapshot();
        snapshot.standing_roles.push(mast_proto::StandingRole {
            id: mast_proto::standing_role_id(mast_proto::StandingRoleKind::Manager, HOUSEKEEPING),
            role: mast_proto::StandingRoleKind::Manager,
            scope_item_id: HOUSEKEEPING.into(),
            current_chat_id: Some(CHAT_API.into()),
            chain: vec![CHAT_API.into()],
            fallback_chain: Vec::new(),
            state: mast_proto::StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
            disabled_at_ms: None,
        });
        cx.update(|_, cx| {
            crate::history::init(Default::default(), Default::default(), Default::default(), Default::default(), cx)
        });
        let calls = seed(&shell, cx, snapshot, true, validated_ok(), launched("chat-x"));
        draw(cx);
        shell
            .update(cx, |shell, cx| shell.open_start_manager("s1", HOUSEKEEPING, cx))
            .unwrap();
        shell.read_with(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none());
            assert_eq!(shell.state.read(cx).selected_chat.as_deref(), Some(CHAT_API));
        });
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());
        let refused = shell.update(cx, |shell, cx| shell.open_start_manager("s1", LAUNCH, cx));
        assert_eq!(refused, Err("Only a project has a Manager"));
    }

    /// A configuration whose primary repository's checkout is not the
    /// execution root offers no worktree choice and says why; the launch
    /// sends none.
    #[gpui::test]
    fn worktree_choice_is_hidden_when_the_root_is_not_the_primary_checkout(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-launch"),
        );
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", LAUNCH, cx))
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-worktree-unavailable").is_some());
        assert!(cx.debug_bounds("start-chat-worktree-new").is_none());
        assert!(cx.debug_bounds("start-chat-worktree-workspace").is_none());
        assert!(calls_to(&calls, mast_rpc::methods::DESCRIBE_EXECUTION_REPOSITORY).is_empty());
        set_prompt(&shell, cx, "Ship the launch page");
        click(cx, "start-chat-start");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert!(
            creates[0].get("worktreeChoice").is_none(),
            "{:?}",
            creates[0]
        );
    }

    /// Blocking validation shows each error's remediation and keeps Start
    /// from sending; a host-side validation rejection splits into message
    /// and remediation; a new worktree carries its name.
    #[gpui::test]
    fn blocked_validation_and_host_rejections_show_remediation(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let offline = serde_json::to_value(
            mast_proto::ValidateExecutionConfigurationReply::from_result(
                None,
                Err(vec![mast_proto::ExecutionValidationError::DeviceOffline {
                    device_id: "d".into(),
                    detail: String::new(),
                }]),
            ),
        )
        .unwrap();
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            offline,
            launched("x"),
        );
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", API, cx))
            .unwrap();
        draw(cx);
        assert!(
            cx.debug_bounds("start-chat-validation-device-offline")
                .is_some()
        );
        assert!(cx.debug_bounds("start-chat-issue-0").is_some());
        assert!(cx.debug_bounds("start-chat-revalidate").is_some());
        set_prompt(&shell, cx, "Ship it");
        click(cx, "start-chat-start");
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());

        // Validation passes now, but the host rejects at launch.
        let error = mast_proto::ExecutionValidationError::WorktreePruned {
            repo_id: "repo:flagship".into(),
            worktree_id: "wt".into(),
            path: "/work/alpha/.worktrees/gone".into(),
        };
        let wire = format!(
            "work-outline/invalid: execution-scope:{}: {}. {}",
            error.code(),
            error.message(),
            error.remediation()
        );
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            Arc::new(Mutex::new(Box::new(move |_: &serde_json::Value| {
                Err(mast_rpc::RpcError::Failed(wire.clone()))
            }))),
        );
        click(cx, "start-chat-revalidate");
        assert!(cx.debug_bounds("start-chat-validation-ready").is_some());
        click(cx, "start-chat-worktree-new");
        shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("open");
            };
            assert_eq!(dialog.worktree_name.read(cx).text(), "ship-it");
        });
        click(cx, "start-chat-start");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1, "coded failures are not retried");
        assert_eq!(
            creates[0]["worktreeChoice"],
            serde_json::json!({"type": "createNew", "name": "ship-it"})
        );
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("open");
            };
            let failure = dialog.failure.as_ref().unwrap();
            assert_eq!(failure.code.as_deref(), Some("worktreePruned"));
            assert!(failure.message.contains("/work/alpha/.worktrees/gone"));
            assert_eq!(failure.remediation.as_deref(), Some(error.remediation()));
        });
        assert!(cx.debug_bounds("start-chat-failure-message").is_some());
    }

    /// Effective Instructions open expanded when they changed since the
    /// item's last launch; an owner without the launch capability blocks;
    /// a rejected first Turn keeps the created Chat reachable.
    #[gpui::test]
    fn instructions_capability_and_rejected_turns(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        let instructions = crate::work_outline::instructions::fixture::snapshot("s1");
        snapshot.instructions = instructions.instructions;
        snapshot.chat_instruction_states = instructions.chat_instruction_states;
        snapshot.revisions = instructions.revisions;
        let rejected: Reply = Arc::new(Mutex::new(Box::new(|_: &serde_json::Value| {
            Ok(serde_json::json!({
                "chatId": "chat-made", "messageId": "m", "commandId": "k",
                "executionRoot": "/work/alpha/flagship", "state": "rejected",
                "detail": "codex is not installed",
            }))
        })));
        seed(&shell, cx, snapshot.clone(), true, validated_ok(), rejected);
        // API: chat-api applied an older revision → changed → expanded.
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", API, cx))
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-instructions-changed").is_some());
        assert!(cx.debug_bounds("start-chat-instructions").is_some());
        set_prompt(&shell, cx, "Document the endpoints");
        click(cx, "start-chat-start");
        assert!(cx.debug_bounds("start-chat-rejected").is_some());
        assert!(cx.debug_bounds("start-chat-open-rejected").is_some());
        // (Below the fold of the scrolling body in the test window.)
        shell.update(cx, |shell, cx| shell.open_rejected_start_chat(cx));
        draw(cx);
        shell.read_with(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none());
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("chat-made")
            );
        });

        // Auth: chat-auth runs the current revision → collapsed.
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", API_AUTH, cx))
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-instructions-changed").is_none());
        assert!(cx.debug_bounds("start-chat-instructions").is_none());

        // An owner without `work-outline-launch-v1`: blocked up front.
        let calls = seed(&shell, cx, snapshot, false, validated_ok(), launched("x"));
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", API_AUTH, cx))
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-blocker").is_some());
        set_prompt(&shell, cx, "Anything");
        click(cx, "start-chat-start");
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());

        // Archived items cannot start Chats.
        let error = shell.update(cx, |shell, cx| shell.open_start_chat("s1", RETIRED, cx));
        assert!(error.is_err());
    }

    fn prompt_skills(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) -> Vec<String> {
        shell.update(cx, |shell, cx| {
            let skills = shell.start_chat_dialog().unwrap().skills.clone();
            let names = skills.read(cx).visible_names();
            if skills.read(cx).is_open() {
                names
            } else {
                Vec::new()
            }
        })
    }

    fn prompt_text(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) -> String {
        shell.update(cx, |shell, cx| {
            let input = shell.start_chat_dialog().unwrap().input.clone();
            input.read(cx).text().to_owned()
        })
    }

    /// `/` in the prompt lists the picked agent's skills for the item's
    /// resolved execution root (not the Space folder), on the owning device;
    /// arrows move, Enter accepts the composer's own `/name` form without
    /// starting, and Esc closes the list but not the dialog.
    #[gpui::test]
    fn prompt_offers_skills_for_the_resolved_execution_root(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-new"),
        );
        // Auth inherits API's configuration: root /work/alpha/flagship.
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", API_AUTH, cx))
            .unwrap();
        draw(cx);
        let focus = shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            dialog.input_focus(cx)
        });
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&focus, cx);
        });
        draw(cx);
        cx.simulate_input("Fix it with /");
        draw(cx);
        let lists = calls_to(&calls, mast_rpc::methods::LIST_COMMANDS);
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0]["cwd"], "/work/alpha/flagship");
        assert_eq!(lists[0]["targetDeviceId"], "d");
        assert!(lists[0]["harness"].is_string());
        // Start Chat keeps the harness's built-in commands.
        assert_eq!(
            prompt_skills(&shell, cx),
            vec!["code-review", "open-pr", "compact"]
        );
        assert!(cx.debug_bounds("skill-completion").is_some());
        assert!(cx.debug_bounds("skill-completion-row-1").is_some());

        // Esc closes the list; the dialog stays.
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(prompt_skills(&shell, cx).is_empty());
        assert!(cx.debug_bounds("skill-completion").is_none());
        assert!(cx.debug_bounds("start-chat").is_some(), "dialog stays open");

        // Typing reopens and filters from the cache; Down + Enter accepts.
        cx.simulate_input("o");
        draw(cx);
        assert_eq!(calls_to(&calls, mast_rpc::methods::LIST_COMMANDS).len(), 1);
        let names = prompt_skills(&shell, cx);
        assert!(!names.is_empty() && names.contains(&"open-pr".to_owned()));
        let open_pr = names.iter().position(|name| name == "open-pr").unwrap();
        for _ in 0..open_pr {
            cx.simulate_keystrokes("down");
        }
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(prompt_text(&shell, cx), "Fix it with /open-pr ");
        assert!(prompt_skills(&shell, cx).is_empty());
        assert!(
            calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty(),
            "Enter accepted the skill instead of starting"
        );

        // Tab accepts too.
        cx.simulate_input("/cod");
        draw(cx);
        assert_eq!(prompt_skills(&shell, cx), vec!["code-review"]);
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_eq!(
            prompt_text(&shell, cx),
            "Fix it with /open-pr /code-review "
        );
    }

    /// An item rooted at a submodule folder below the Space path (the
    /// Design item: root `<Space>/ui`, `ui` bound as a pinned non-primary
    /// member) lists that folder's skills, never the Space folder's.
    #[gpui::test]
    fn prompt_offers_skills_for_a_submodule_root_below_the_space(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        let scope = ExecutionScope::WorkItem {
            work_item_id: HOUSEKEEPING.into(),
        };
        let mut binding = execution_fixture::binding("repo:ui", "/work/alpha/ui", true, false);
        binding.worktree_id = Some("checkout:ui".into());
        binding.worktree_path = Some("/work/alpha/ui".into());
        snapshot
            .execution_configurations
            .push(mast_proto::ExecutionConfigurationView {
                id: scope.row_id(),
                space_id: "s1".into(),
                work_item_id: Some(HOUSEKEEPING.into()),
                configuration: Some(mast_proto::ExecutionConfiguration {
                    execution_root: "/work/alpha/ui".into(),
                    bindings: vec![binding],
                    schema: 1,
                }),
                invalid_reason: None,
                updated_by: None,
                updated_at: 1,
            });
        let calls = seed(
            &shell,
            cx,
            snapshot,
            true,
            validated_ok(),
            launched("chat-new"),
        );
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        let focus = shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            dialog.input_focus(cx)
        });
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&focus, cx);
        });
        draw(cx);
        cx.simulate_input("/");
        draw(cx);
        let lists = calls_to(&calls, mast_rpc::methods::LIST_COMMANDS);
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0]["cwd"], "/work/alpha/ui");
        assert_eq!(lists[0]["targetDeviceId"], "d");
        assert!(!prompt_skills(&shell, cx).is_empty());
    }

    /// The prompt grows with its text from three rows up to 40% of the
    /// window, then scrolls internally with the caret in view; the wheel
    /// scrolls it; nothing caps (and clips) it from outside.
    #[gpui::test]
    fn prompt_grows_to_the_cap_then_scrolls(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-new"),
        );
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        let height = |cx: &mut gpui::VisualTestContext| {
            f32::from(cx.debug_bounds("start-chat-prompt").unwrap().size.height)
        };
        let window_height = cx.update(|window, _| f32::from(window.viewport_size().height));
        let empty = height(cx);
        set_prompt(&shell, cx, "one line");
        draw(cx);
        assert_eq!(height(cx), empty, "three rows minimum");
        set_prompt(&shell, cx, &["line"; 8].join("\n"));
        draw(cx);
        let grown = height(cx);
        assert!(
            grown > empty + 30.0,
            "grows with content: {grown} vs {empty}"
        );
        let long = (0..200)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        set_prompt(&shell, cx, &long);
        draw(cx);
        let capped = height(cx);
        assert!(capped > grown);
        assert!(
            capped <= window_height * crate::composer::AUTO_GROW_MAX_FRACTION + 16.0,
            "capped at 40% of the window: {capped} of {window_height}"
        );
        let input = shell.update(cx, |shell, _| {
            shell.start_chat_dialog().unwrap().input.clone()
        });
        input.read_with(cx, |input, _| {
            assert!(input.scroll_top() > 0.0, "scrolled to the caret");
            assert!(input.caret_in_view());
        });
        let before = input.read_with(cx, |input, _| input.scroll_top());
        let center = cx.debug_bounds("start-chat-prompt").unwrap().center();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: center,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.0), px(120.0))),
            ..Default::default()
        });
        draw(cx);
        let after = input.read_with(cx, |input, _| input.scroll_top());
        assert!(
            after < before,
            "the wheel scrolls inside: {after} vs {before}"
        );
    }

    /// Claude Code (Fable first, as the live catalog leads) and Codex.
    fn picker_catalog() -> (
        Vec<mast_engine::registry::HarnessDescriptor>,
        Vec<(mast_proto::HarnessId, Vec<mast_proto::Model>)>,
    ) {
        let harnesses = serde_json::from_value(serde_json::json!([
            {"id": "claude-code", "name": "Claude Code", "supportsSteering": true,
             "steeringMode": "step-boundary", "reasoningLevels": []},
            {"id": "codex", "name": "Codex", "supportsSteering": true,
             "steeringMode": "step-boundary", "reasoningLevels": []},
        ]))
        .unwrap();
        let claude = serde_json::from_value(serde_json::json!([
            {"id": "fable", "label": "Fable", "reasoningLevels": ["low", "medium", "high"]},
            {"id": "opus", "label": "Opus", "reasoningLevels": ["low", "medium", "high"]},
            {"id": "sonnet", "label": "Sonnet", "reasoningLevels": ["low", "medium", "high"]},
        ]))
        .unwrap();
        let codex = serde_json::from_value(serde_json::json!([
            {"id": "gpt-5.4", "label": "GPT-5.4", "reasoningLevels": ["low", "medium", "high"]},
        ]))
        .unwrap();
        (
            harnesses,
            vec![
                (mast_proto::HarnessId::ClaudeCode, claude),
                (mast_proto::HarnessId::Codex, codex),
            ],
        )
    }

    /// The composer remembers Claude Code · Opus · Medium for new chats
    /// while a Codex chat is selected; its catalog is loaded for device `d`.
    fn seed_composer_picker(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) {
        // A selected chat renders the chat route (its history columns).
        cx.update(|_, cx| {
            crate::history::init(
                Default::default(),
                Default::default(),
                Default::default(),
                Default::default(),
                cx,
            )
        });
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.selected_space = Some("s1".into());
                state.selected_chat = Some(CHAT_API.into());
                state.apply_chat_config(
                    CHAT_API,
                    mast_proto::ChatConfig { approval_rules: false,
                        harness: mast_proto::HarnessId::Codex,
                        model: Some("gpt-5.4".into()),
                        reasoning: Some(mast_proto::ReasoningLevel::Low),
                        model_options: Default::default(),
                        sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
                        auto_approve: true,
                    },
                );
            });
            let pickers = shell.composer.read(cx).pickers().clone();
            pickers.update(cx, |pickers, cx| {
                let (harnesses, models) = picker_catalog();
                pickers.seed_catalog_for_tests(harnesses, models, cx);
                let defaults = pickers.defaults_mut_for_tests();
                defaults.remember_model(
                    mast_proto::HarnessId::ClaudeCode,
                    "opus".into(),
                    "Opus".into(),
                );
                defaults.reasoning = Some(mast_proto::ReasoningLevel::Medium);
            });
        });
    }

    fn dialog_pickers(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext) -> Entity<Pickers> {
        shell.update(cx, |shell, _| shell.start_chat_pickers().expect("dialog"))
    }

    fn focused(cx: &mut gpui::VisualTestContext, handle: &FocusHandle) -> bool {
        let handle = handle.clone();
        cx.update(|window, _| handle.is_focused(window))
    }

    /// The dialog hosts the composer's own model and approval chips, starts
    /// from exactly what a brand-new regular chat would use (the remembered
    /// Opus · Medium, not the harness's first model nor the selected chat's
    /// Codex config), and Start sends the picked model/effort/approval as the
    /// composer's `createChat` config — which the composer then remembers.
    #[gpui::test]
    fn start_chat_uses_the_composer_picker_and_sends_its_config(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-new"),
        );
        seed_composer_picker(&shell, cx);
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-agent").is_some());
        assert!(
            cx.debug_bounds("picker-model").is_some(),
            "the composer's model chip"
        );
        assert!(
            cx.debug_bounds("picker-approval-mode").is_some(),
            "the approval chip"
        );
        assert!(
            cx.debug_bounds("start-chat-agent-0").is_none(),
            "no harness list"
        );

        let pickers = dialog_pickers(&shell, cx);
        let initial = pickers.read_with(cx, |pickers, cx| pickers.resolved(cx));
        assert_eq!(initial.harness, Some(mast_proto::HarnessId::ClaudeCode));
        assert_eq!(
            initial.model.as_deref(),
            Some("opus"),
            "not forced to Fable"
        );
        assert_eq!(initial.reasoning, Some(mast_proto::ReasoningLevel::Medium));
        assert!(!initial.auto_approve, "new chats start at Ask");
        // Identical to the composer's own new-chat canvas resolution.
        let composer_pickers =
            shell.update(cx, |shell, cx| shell.composer.read(cx).pickers().clone());
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, cx| {
                state.selected_chat = None;
                cx.notify();
            })
        });
        draw(cx);
        let new_chat = composer_pickers.read_with(cx, |pickers, cx| pickers.resolved(cx));
        assert_eq!(initial, new_chat);

        // Keyboard: type, Tab to the model chip, Enter opens the composer's
        // picker; a search + Enter picks a model without starting the chat.
        let prompt = shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            dialog.input_focus(cx)
        });
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&prompt, cx);
        });
        draw(cx);
        cx.simulate_input("Ship it");
        let (model_chip, approval_chip) = pickers.read_with(cx, |pickers, _| {
            (
                pickers.model_chip_focus().clone(),
                pickers.approval_chip_focus().clone(),
            )
        });
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert!(focused(cx, &model_chip), "Tab reaches the model chip");
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert!(focused(cx, &approval_chip));
        cx.simulate_keystrokes("space");
        draw(cx);
        assert!(pickers.read_with(cx, |pickers, cx| pickers.resolved(cx).approval_rules));
        cx.simulate_keystrokes("space");
        draw(cx);
        assert!(pickers.read_with(cx, |pickers, cx| pickers.resolved(cx).auto_approve));
        cx.simulate_keystrokes("shift-tab");
        draw(cx);
        assert!(focused(cx, &model_chip));
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(pickers.read_with(cx, |pickers, _| pickers.is_open()));
        cx.simulate_input("sonnet");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            pickers
                .read_with(cx, |pickers, cx| pickers.resolved(cx).model)
                .as_deref(),
            Some("sonnet")
        );
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());
        pickers.update(cx, |pickers, cx| {
            pickers.pick_reasoning_for_tests(mast_proto::ReasoningLevel::High, cx)
        });
        // Esc closes the picker only and hands focus back to the prompt.
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(!pickers.read_with(cx, |pickers, _| pickers.is_open()));
        assert!(cx.debug_bounds("start-chat").is_some(), "dialog stays open");
        assert!(focused(cx, &prompt));

        // Enter in the prompt starts with the picked config.
        cx.simulate_keystrokes("enter");
        draw(cx);
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["initialPrompt"]["text"], "Ship it");
        assert_eq!(
            creates[0]["config"],
            serde_json::to_value(mast_proto::ChatConfig { approval_rules: false,
                harness: mast_proto::HarnessId::ClaudeCode,
                model: Some("sonnet".into()),
                reasoning: Some(mast_proto::ReasoningLevel::High),
                model_options: Default::default(),
                sandbox: mast_proto::SandboxLevel::WorkspaceWrite,
                auto_approve: true,
            })
            .unwrap()
        );
        // The started chat's picks are the composer's last-used selection.
        composer_pickers.read_with(cx, |pickers, _| {
            let defaults = pickers.new_chat_defaults();
            assert_eq!(
                defaults
                    .model_for(mast_proto::HarnessId::ClaudeCode)
                    .map(|m| m.id.as_str()),
                Some("sonnet")
            );
            assert_eq!(defaults.reasoning, Some(mast_proto::ReasoningLevel::High));
        });
        shell.read_with(cx, |shell, _| assert!(shell.work_outline_modal.is_none()));
    }

    /// A Space Worker default seeds the dialog's picker and names its source;
    /// the start sends that config, and the composer's own picks stay as they were.
    #[gpui::test]
    fn a_prefilled_start_does_not_adopt_the_composers_sticky_picks_until_the_user_changes_one(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.space_settings.role_model_defaults.set(
            mast_proto::LaunchRole::Worker,
            mast_proto::RoleModelSetting {
                model: mast_proto::FieldSetting::Value(mast_proto::StandingRoleModel {
                    harness: "claude-code".into(),
                    model: Some("sonnet".into()),
                }),
                effort: mast_proto::FieldSetting::Value(mast_proto::ReasoningLevel::High),
                ..Default::default()
            },
        );
        let calls = seed(&shell, cx, snapshot, true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-model-source").is_some(), "the source label");
        let pickers = dialog_pickers(&shell, cx);
        let seeded = pickers.read_with(cx, |pickers, cx| pickers.resolved(cx));
        assert_eq!(seeded.model.as_deref(), Some("sonnet"));
        assert_eq!(seeded.reasoning, Some(mast_proto::ReasoningLevel::High));

        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["config"]["model"], "sonnet");
        assert_eq!(creates[0]["config"]["reasoning"], "high");
        assert!(creates[0].get("launchRole").is_none_or(|role| role.is_null()), "a user start names no role");
        let composer_pickers = shell.update(cx, |shell, cx| shell.composer.read(cx).pickers().clone());
        composer_pickers.read_with(cx, |pickers, _| {
            let defaults = pickers.new_chat_defaults();
            assert_ne!(
                defaults.model_for(mast_proto::HarnessId::ClaudeCode).map(|m| m.id.as_str()),
                Some("sonnet"),
                "a seeded default is not the composer's sticky pick"
            );
        });
    }

    fn sonnet_high_snapshot(effort: mast_proto::ReasoningLevel) -> WorkOutlineSnapshot {
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.space_settings.role_model_defaults.set(
            mast_proto::LaunchRole::Worker,
            mast_proto::RoleModelSetting {
                model: mast_proto::FieldSetting::Value(mast_proto::StandingRoleModel {
                    harness: "claude-code".into(),
                    model: Some("sonnet".into()),
                }),
                effort: mast_proto::FieldSetting::Value(effort),
                ..Default::default()
            },
        );
        snapshot
    }

    /// A seeded effort the model's ladder does not list is lowered to the
    /// model's default level once the catalog is loaded, and still counts as
    /// the seeded pick.
    #[gpui::test]
    fn a_seeded_effort_outside_the_models_ladder_is_clamped_to_it(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(&shell, cx, sonnet_high_snapshot(mast_proto::ReasoningLevel::XHigh), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        let pickers = dialog_pickers(&shell, cx);
        assert_eq!(
            pickers.read_with(cx, |pickers, _| pickers.draft().reasoning),
            Some(mast_proto::ReasoningLevel::High),
            "the sonnet ladder is low, medium and high"
        );
        shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            assert!(dialog.prefill_unchanged(cx), "the clamped effort is the seeded one");
        });
        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["config"]["reasoning"], "high");
    }

    /// Changing the effort adopts the effort only: the seeded model is not the
    /// composer's pick, and a pick the composer made meanwhile is not undone.
    #[gpui::test]
    fn a_changed_effort_is_adopted_but_the_seeded_model_and_the_composers_own_pick_are_not(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(&shell, cx, sonnet_high_snapshot(mast_proto::ReasoningLevel::High), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        let composer_pickers = shell.update(cx, |shell, cx| shell.composer.read(cx).pickers().clone());
        composer_pickers.update(cx, |pickers, _| {
            pickers
                .defaults_mut_for_tests()
                .remember_model(mast_proto::HarnessId::ClaudeCode, "fable".into(), "Fable".into());
        });
        let pickers = dialog_pickers(&shell, cx);
        pickers.update(cx, |pickers, cx| pickers.pick_reasoning_for_tests(mast_proto::ReasoningLevel::Low, cx));

        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["config"]["model"], "sonnet");
        assert_eq!(creates[0]["config"]["reasoning"], "low");
        composer_pickers.read_with(cx, |pickers, _| {
            let defaults = pickers.new_chat_defaults();
            assert_eq!(defaults.reasoning, Some(mast_proto::ReasoningLevel::Low), "the changed effort is adopted");
            assert_eq!(
                defaults.model_for(mast_proto::HarnessId::ClaudeCode).map(|m| m.id.as_str()),
                Some("fable"),
                "the model was seeded, not chosen: the composer keeps its own"
            );
        });
    }

    /// Changing the model adopts the model only: the seeded effort is not the
    /// composer's pick.
    #[gpui::test]
    fn a_changed_model_is_adopted_but_the_seeded_effort_is_not(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(&shell, cx, sonnet_high_snapshot(mast_proto::ReasoningLevel::High), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        let pickers = dialog_pickers(&shell, cx);
        pickers.update(cx, |pickers, cx| pickers.pick_model_for_tests("fable", cx));

        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["config"]["model"], "fable");
        assert_eq!(creates[0]["config"]["reasoning"], "high");
        let composer_pickers = shell.update(cx, |shell, cx| shell.composer.read(cx).pickers().clone());
        composer_pickers.read_with(cx, |pickers, _| {
            let defaults = pickers.new_chat_defaults();
            assert_eq!(
                defaults.model_for(mast_proto::HarnessId::ClaudeCode).map(|m| m.id.as_str()),
                Some("fable"),
                "the changed model is adopted"
            );
            assert_eq!(
                defaults.reasoning,
                Some(mast_proto::ReasoningLevel::Medium),
                "the seeded effort is not the composer's pick"
            );
        });
    }

    /// A Codex Worker default carries its context window into the dialog's
    /// launcher and the start's config, without the composer remembering it.
    #[gpui::test]
    fn a_codex_window_is_seeded_without_touching_the_composers_sticky_options(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let mut snapshot = execution_fixture::snapshot("s1");
        snapshot.space_settings.role_model_defaults.set(
            mast_proto::LaunchRole::Worker,
            mast_proto::RoleModelSetting {
                model: mast_proto::FieldSetting::Value(mast_proto::StandingRoleModel {
                    harness: "codex".into(),
                    model: Some("gpt-5.4".into()),
                }),
                effort: mast_proto::FieldSetting::Value(mast_proto::ReasoningLevel::High),
                context_window: mast_proto::FieldSetting::Value(500_000),
                ..Default::default()
            },
        );
        let calls = seed(&shell, cx, snapshot, true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        let composer_pickers = shell.update(cx, |shell, cx| shell.composer.read(cx).pickers().clone());
        composer_pickers.update(cx, |pickers, cx| {
            let (harnesses, mut models) = picker_catalog();
            for (harness, list) in &mut models {
                if *harness != mast_proto::HarnessId::Codex {
                    continue;
                }
                for model in list {
                    model.options = vec![mast_proto::ModelOption {
                        id: "contextWindow".into(),
                        label: "Context window".into(),
                        choices: ["250000", "500000"]
                            .into_iter()
                            .map(|id| mast_proto::ModelOptionChoice { id: id.into(), label: id.into() })
                            .collect(),
                        default_choice: "250000".into(),
                    }];
                }
            }
            pickers.seed_catalog_for_tests(harnesses, models, cx);
        });
        shell
            .update(cx, |shell, cx| shell.open_start_chat("s1", HOUSEKEEPING, cx))
            .unwrap();
        draw(cx);
        let pickers = dialog_pickers(&shell, cx);
        let seeded = pickers.read_with(cx, |pickers, cx| pickers.resolved(cx));
        assert_eq!(seeded.harness, Some(mast_proto::HarnessId::Codex));
        assert_eq!(seeded.model_options.get("contextWindow"), Some(&serde_json::json!("500000")));
        shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            assert!(dialog.prefill_unchanged(cx), "the seeded window counts as the seeded pick");
        });

        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["config"]["harness"], "codex");
        assert_eq!(creates[0]["config"]["modelOptions"]["contextWindow"], "500000");
        composer_pickers.read_with(cx, |pickers, _| {
            let defaults = pickers.new_chat_defaults();
            assert!(
                defaults
                    .model_options_for(mast_proto::HarnessId::Codex, "gpt-5.4")
                    .is_none_or(|options| !options.contains_key("contextWindow")),
                "a seeded window is not the composer's sticky option"
            );
        });
    }

    fn seed_accounts(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, with_account: bool) {
        use mast_proto::{
            HarnessId, ManagedAccount, ManagedAccountsSnapshot, ProjectAccountDefault,
        };
        let snapshot = if with_account {
            ManagedAccountsSnapshot {
                accounts: vec![ManagedAccount {
                    id: "a1".into(),
                    harness: HarnessId::ClaudeCode,
                    label: "Work".into(),
                    email: Some("work@example.com".into()),
                    signed_in: true,
                    plan_label: None,
                    usage_windows: Vec::new(),
                    usage_note: None,
                }],
                project_defaults: vec![ProjectAccountDefault {
                    space_id: "s1".into(),
                    harness: HarnessId::ClaudeCode,
                    account_id: Some("a1".into()),
                }],
                ..Default::default()
            }
        } else {
            ManagedAccountsSnapshot::default()
        };
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.set_managed_accounts(Some("d"), snapshot);
            })
        });
    }

    fn start_with_prompt(shell: &Entity<Shell>, cx: &mut gpui::VisualTestContext, text: &str) {
        let prompt = shell.read_with(cx, |shell, cx| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            dialog.input_focus(cx)
        });
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&prompt, cx);
        });
        draw(cx);
        cx.simulate_input(text);
        cx.simulate_keystrokes("enter");
        draw(cx);
    }

    #[gpui::test]
    fn signed_out_account_notice_does_not_prevent_start(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(&shell, cx, execution_fixture::snapshot("s1"), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        seed_accounts(&shell, cx, false);
        shell.update(cx, |shell, cx| shell.open_start_chat("s1", HOUSEKEEPING, cx)).unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-sign-in-notice").is_none());
        shell.update(cx, |shell, cx| {
            shell.start_chat_dialog().unwrap().sign_in_status.insert(mast_proto::HarnessId::ClaudeCode, (false, std::time::Instant::now()));
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("start-chat-sign-in-notice").is_none());
        shell.update(cx, |shell, cx| {
            shell.start_chat_dialog().unwrap().sign_in_status.insert(mast_proto::HarnessId::ClaudeCode, (true, std::time::Instant::now()));
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("start-chat-sign-in-notice").is_some());
        assert!(cx.debug_bounds("start-chat-sign-in").is_some());
        start_with_prompt(&shell, cx, "Proceed");
        assert!(calls.lock().unwrap().iter().any(|(method, _)| method == mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM));
    }

    #[gpui::test]
    fn managed_signed_out_account_shows_notice(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, execution_fixture::snapshot("s1"), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        seed_accounts(&shell, cx, true);
        shell.update(cx, |shell, cx| {
            let mut snapshot = shell.state.read(cx).managed_accounts_for(Some("d")).unwrap().clone();
            snapshot.accounts[0].signed_in = false;
            shell.state.update(cx, |state, _| { state.set_managed_accounts(Some("d"), snapshot); });
            shell.open_start_chat("s1", HOUSEKEEPING, cx).unwrap();
        });
        draw(cx);
        assert!(cx.debug_bounds("start-chat-sign-in-notice").is_some());
    }

    #[gpui::test]
    fn signed_out_notice_opens_sign_in_settings(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, execution_fixture::snapshot("s1"), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        seed_accounts(&shell, cx, false);
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.accounts_rpc_override = Some(Arc::new(|method, _| {
                    if method == methods::LOCAL_AGENT_SIGN_IN_STATUS { Ok(serde_json::json!("signed_out")) }
                    else { Err("fixture".into()) }
                }));
            });
            shell.open_start_chat("s1", HOUSEKEEPING, cx).unwrap();
        });
        draw(cx);
        assert!(cx.debug_bounds("start-chat-sign-in").is_some());
        set_prompt(&shell, cx, "Keep this draft");
        click(cx, "start-chat-sign-in");
        shell.read_with(cx, |shell, cx| {
            assert!(matches!(shell.route, Route::Settings(SettingsSection::Agents)));
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else { panic!("draft dialog"); };
            assert_eq!(dialog.input.read(cx).text(), "Keep this draft");
        });
    }

    #[gpui::test]
    fn new_chat_composer_shows_sign_in_action(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(&shell, cx, execution_fixture::snapshot("s1"), true, validated_ok(), launched("chat-new"));
        seed_composer_picker(&shell, cx);
        seed_accounts(&shell, cx, false);
        shell.update(cx, |shell, cx| {
            shell.state.update(cx, |state, _| {
                state.accounts_rpc_override = Some(Arc::new(|method, _| {
                    if method == methods::LOCAL_AGENT_SIGN_IN_STATUS { Ok(serde_json::json!("signed_out")) }
                    else { Err("fixture".into()) }
                }));
            });
            shell.open_new_session_from_overview(cx);
        });
        draw(cx);
        assert!(cx.debug_bounds("composer-sign-in-notice").is_some());
        click_when_settled(cx, "composer-sign-in");
        shell.read_with(cx, |shell, _| assert!(matches!(shell.route, Route::Settings(SettingsSection::Agents))));
    }

    /// The account chip names the project's default; picking another account
    /// overrides it for this one chat and Start sends the pick.
    #[gpui::test]
    fn start_chat_account_chip_overrides_the_project_default_for_one_chat(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-new"),
        );
        seed_composer_picker(&shell, cx);
        seed_accounts(&shell, cx, true);
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-account").is_some());
        assert!(
            cx.debug_bounds("start-chat-account-0").is_none(),
            "closed until the chip is clicked"
        );
        click(cx, "start-chat-account-chip");
        draw(cx);
        // Default, then the one managed account.
        assert!(cx.debug_bounds("start-chat-account-0").is_some());
        assert!(cx.debug_bounds("start-chat-account-1").is_some());
        assert!(cx.debug_bounds("start-chat-account-2").is_none());
        click(cx, "start-chat-account-0");
        draw(cx);
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            assert_eq!(dialog.account_choice, Some(None), "Default, this chat only");
            assert!(!dialog.account_open);
        });
        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert_eq!(creates[0]["accountId"], "", "empty = the Default login");
    }

    /// Without an override the launch carries no account (the project's
    /// default resolves at the first run), and with no managed accounts the
    /// chip stays out of the dialog.
    #[gpui::test]
    fn start_chat_without_an_override_sends_no_account(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-new"),
        );
        seed_composer_picker(&shell, cx);
        seed_accounts(&shell, cx, false);
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        assert!(cx.debug_bounds("start-chat-account").is_none());
        start_with_prompt(&shell, cx, "Ship it");
        let creates = calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM);
        assert_eq!(creates.len(), 1);
        assert!(creates[0].get("accountId").is_none());
    }

    type PrCalls = Arc<Mutex<Vec<serde_json::Value>>>;

    /// Answer `StartPrReview` from `answer`, recording every request.
    fn script_pr_review(
        shell: &Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        answer: impl Fn(&serde_json::Value) -> Result<serde_json::Value, String> + Send + Sync + 'static,
    ) -> PrCalls {
        let calls: PrCalls = Arc::default();
        let sink = calls.clone();
        shell.update(cx, |shell, _| {
            shell.pr_review_script = Some(Arc::new(move |params| {
                sink.lock().unwrap().push(params.clone());
                answer(params)
            }));
        });
        calls
    }

    fn pr_reply(chat: &str) -> serde_json::Value {
        serde_json::json!({
            "chatId": chat, "spaceId": "s1", "deviceId": "d",
            "title": "Review flagship#7: Add X",
            "prUrl": "https://github.com/acme/flagship/pull/7",
            "branch": "feature-x", "checkoutPath": "/work/alpha",
            "checkoutKind": "canonicalCheckout", "cwd": "/work/alpha",
            "behindBy": 0, "prompt": "/code-review …",
        })
    }

    fn open_pr_dialog(
        shell: &Entity<Shell>,
        cx: &mut gpui::VisualTestContext,
        action: PrReviewAction,
    ) {
        shell
            .update(cx, |shell, cx| {
                shell.open_start_pr_review(
                    PrReference::parse("acme/flagship#7").unwrap(),
                    action,
                    Some(("s1".into(), HOUSEKEEPING.into())),
                    cx,
                )
            })
            .unwrap();
        draw(cx);
    }

    /// A PR start opens the regular dialog, pre-filled with the review
    /// prompt, the PR link and where it runs, and the composer's model
    /// picker; nothing reaches the host until Start, which sends the picked
    /// model with the same item filing.
    #[gpui::test]
    fn a_pr_start_opens_the_dialog_and_starts_with_the_picked_model(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        let calls = seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("unused"),
        );
        seed_composer_picker(&shell, cx);
        let pr_calls = script_pr_review(&shell, cx, |_| Ok(pr_reply("chat-review")));
        open_pr_dialog(&shell, cx, PrReviewAction::CodeReview);

        for selector in [
            "start-chat",
            "start-chat-pr-prompt",
            "start-chat-pr-link",
            "start-chat-pr-root",
            "start-chat-agent",
            "picker-model",
            "picker-approval-mode",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector} renders");
        }
        assert!(
            cx.debug_bounds("start-chat-prompt").is_none(),
            "no work-item prompt box"
        );
        shell.read_with(cx, |shell, _| {
            let Some(WorkOutlineModal::StartChat(dialog)) = &shell.work_outline_modal else {
                panic!("dialog");
            };
            let pr = dialog.pr.as_ref().expect("PR mode");
            assert_eq!(
                pr.reference.url(),
                "https://github.com/acme/flagship/pull/7"
            );
            assert_eq!(
                crate::pr_review_launch::prompt_preview(pr.action, &pr.reference.url()),
                "Space PR review prompt: https://github.com/acme/flagship/pull/7"
            );
            assert_eq!(pr.item, Some(("s1".to_string(), HOUSEKEEPING.to_string())));
        });
        assert!(
            pr_calls.lock().unwrap().is_empty(),
            "opening starts nothing"
        );
        assert!(calls_to(&calls, mast_rpc::methods::CREATE_CHAT_FOR_WORK_ITEM).is_empty());

        // Starts from the composer's remembered Opus; pick Sonnet by keyboard
        // (focus starts on the dialog, Tab walks to the model chip).
        let pickers = dialog_pickers(&shell, cx);
        assert_eq!(
            pickers
                .read_with(cx, |pickers, cx| pickers.resolved(cx).model)
                .as_deref(),
            Some("opus")
        );
        cx.update(|window, _| window.activate_window());
        draw(cx);
        let model_chip = pickers.read_with(cx, |pickers, _| pickers.model_chip_focus().clone());
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert!(focused(cx, &model_chip), "Tab reaches the model chip");
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(pickers.read_with(cx, |pickers, _| pickers.is_open()));
        cx.simulate_input("sonnet");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            pickers
                .read_with(cx, |pickers, cx| pickers.resolved(cx).model)
                .as_deref(),
            Some("sonnet")
        );
        assert!(
            pr_calls.lock().unwrap().is_empty(),
            "picking a model starts nothing"
        );

        // Esc closes the picker only; the dialog stays open and Start sends.
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(!pickers.read_with(cx, |pickers, _| pickers.is_open()));
        assert!(cx.debug_bounds("start-chat").is_some(), "dialog stays open");
        // Focus is back on the dialog, so Enter starts.
        cx.simulate_keystrokes("enter");
        draw(cx);
        let sent = pr_calls.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["repoOwner"], "acme");
        assert_eq!(sent[0]["repoName"], "flagship");
        assert_eq!(sent[0]["number"], 7);
        assert_eq!(sent[0]["action"], "codeReview");
        assert_eq!(sent[0]["spaceId"], "s1");
        assert_eq!(sent[0]["workItemId"], HOUSEKEEPING);
        assert_eq!(sent[0]["fresh"], true);
        assert_eq!(sent[0]["config"]["harness"], "claude-code");
        assert_eq!(sent[0]["config"]["model"], "sonnet");
        shell.read_with(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none(), "the dialog closed");
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("chat-review")
            );
        });
        // The picks are the composer's last-used selection.
        let composer_pickers =
            shell.update(cx, |shell, cx| shell.composer.read(cx).pickers().clone());
        composer_pickers.read_with(cx, |pickers, _| {
            assert_eq!(
                pickers
                    .new_chat_defaults()
                    .model_for(mast_proto::HarnessId::ClaudeCode)
                    .map(|m| m.id.as_str()),
                Some("sonnet")
            );
        });
    }

    /// Enter on the dialog starts, Escape cancels without starting, and a
    /// refusal keeps the dialog so Retry reuses the same operation id.
    #[gpui::test]
    fn a_pr_dialog_starts_on_enter_cancels_on_escape_and_retries_after_a_refusal(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("unused"),
        );
        seed_composer_picker(&shell, cx);
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = refuse.clone();
        let pr_calls = script_pr_review(&shell, cx, move |_| {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                Err("pr-review/fork: PR 7 comes from a fork".into())
            } else {
                Ok(pr_reply("chat-fixed"))
            }
        });
        cx.update(|window, _| window.activate_window());

        open_pr_dialog(&shell, cx, PrReviewAction::FixCi);
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(cx.debug_bounds("start-chat").is_none(), "Escape cancels");
        assert!(pr_calls.lock().unwrap().is_empty());

        open_pr_dialog(&shell, cx, PrReviewAction::FixCi);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(pr_calls.lock().unwrap().len(), 1, "Enter starts");
        assert!(
            cx.debug_bounds("start-chat-failure-message").is_some(),
            "the refusal shows in the dialog, which stays open"
        );
        refuse.store(false, std::sync::atomic::Ordering::SeqCst);
        click(cx, "start-chat-start");
        let sent = pr_calls.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["action"], "fixCi");
        assert_eq!(sent[0]["operationId"], sent[1]["operationId"]);
        shell.read_with(cx, |shell, cx| {
            assert!(shell.work_outline_modal.is_none());
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("chat-fixed")
            );
        });
    }

    /// Esc closes an open picker first, then the dialog.
    #[gpui::test]
    fn escape_closes_the_picker_before_the_dialog(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shell, cx) = test_shell(cx, dir.path());
        seed(
            &shell,
            cx,
            execution_fixture::snapshot("s1"),
            true,
            validated_ok(),
            launched("chat-new"),
        );
        seed_composer_picker(&shell, cx);
        shell
            .update(cx, |shell, cx| {
                shell.open_start_chat("s1", HOUSEKEEPING, cx)
            })
            .unwrap();
        draw(cx);
        cx.update(|window, _| window.activate_window());
        click(cx, "picker-model");
        let pickers = dialog_pickers(&shell, cx);
        assert!(pickers.read_with(cx, |pickers, _| pickers.is_open()));
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(!pickers.read_with(cx, |pickers, _| pickers.is_open()));
        assert!(cx.debug_bounds("start-chat").is_some());
        cx.simulate_keystrokes("escape");
        draw(cx);
        assert!(cx.debug_bounds("start-chat").is_none());
        shell.read_with(cx, |shell, _| assert!(shell.work_outline_modal.is_none()));
    }
}
