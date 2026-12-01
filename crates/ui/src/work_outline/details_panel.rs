//! Work Item Details: the Overview-owned right-side surface (spec
//! "Apply progressive disclosure"; acceptance 26).
//!
//! It is hosted in the Overview's right slot *instead of* the chat panel /
//! subagent peek while open and never touches `chat_panel_open`, the Shell's
//! selection, or the Chat-keyed transcript/diff pane — closing it simply
//! lets the previous panel render again. Description and external
//! references stay collapsed until opened. Every edit goes through
//! `AppState::work_outline_actions()`; archive and draft discard confirm
//! through the Shell-owned modal (`Shell::open_work_outline_confirm`);
//! references open through `Shell::open_work_item_reference`.
//!
//! Milestone 2 adds the collapsed **Instructions** and **Effective
//! instructions** sections, the inheritance toggle, and a Space-root variant
//! (`item_id` empty) that edits Space-root instructions
//! (`details_instructions.rs`). Instruction edits save only on an explicit
//! Save; Cancel discards the draft; closing, switching items, or Escape with
//! an unsaved draft asks "Keep Editing / Discard" first.
use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Subscription,
    WeakEntity, Window, div, prelude::*, px,
};
use mast_proto::{
    ArchiveWorkItemParams, CreateWorkItemExternalReferenceParams, FieldPatch,
    RemoveWorkItemExternalReferenceParams, RestoreWorkItemParams, UpdateWorkItemParams,
    WorkItemChanges,
};

use super::actions::{ActionTask, new_operation_id};
use super::chips::{self, TextTooltip};
use super::command::{
    WorkOutlineArchiveRequest, WorkOutlineConfirmRequest, WorkOutlineParentChoice,
};
use super::model::{self, OutlineChat};
use super::store::{WorkItemEffectiveStatus, WorkItemStatus, WorkItemView, WorkOutlineSnapshot};
use crate::composer::skill_completion::{SkillCompletion, SkillInsertion, SkillSource};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::shell::Shell;
use crate::state::AppState;
use crate::theme::Theme;

#[path = "details_instructions.rs"]
mod instructions_section;
pub(crate) use instructions_section::InstructionDraft;

#[path = "details_execution.rs"]
mod execution_section;

#[path = "details_user_actions.rs"]
mod user_actions_section;

#[path = "details_linear.rs"]
mod linear_section;

#[path = "details_pr_sync.rs"]
mod pr_sync_section;

#[path = "details_friction.rs"]
mod friction_section;

#[path = "details_swarm.rs"]
mod swarm_section;
#[cfg(feature = "snapshot")]
pub(crate) use swarm_section::preview_snapshot as swarm_preview_snapshot;

#[path = "details_pricing.rs"]
mod pricing_section;
#[path = "details_role_models.rs"]
mod role_models_section;

#[path = "details_manager.rs"]
mod manager_section;
#[cfg(feature = "snapshot")]
pub(crate) use manager_section::{preview_chats as manager_preview_chats, preview_snapshot as manager_preview_snapshot};

#[path = "details_templates.rs"]
pub(crate) mod templates_section;

#[path = "details_container_template.rs"]
pub(crate) mod container_template_section;
#[path = "details_convert.rs"]
pub(crate) mod convert_section;
#[path = "details_template_review.rs"]
pub(crate) mod template_review_section;

#[path = "details_artifacts.rs"]
pub(crate) mod artifacts_section;
pub(crate) use user_actions_section::ProposalReview;

/// One change to a Manager's credit fallback chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChainEdit {
    /// A chip click: drop the entry when the chain has it, else add it.
    Toggle(mast_proto::StandingRoleModel),
    Remove(usize),
    Up(usize),
    Down(usize),
}

/// The chain after `edit`, or `None` when the edit changes nothing (a move off
/// either end, a missing row, a chip that would grow a full chain).
pub(crate) fn edit_fallback_chain(chain: &[mast_proto::StandingRoleModel], edit: &ChainEdit) -> Option<Vec<mast_proto::StandingRoleModel>> {
    let mut next = chain.to_vec();
    match edit {
        ChainEdit::Toggle(entry) => match next.iter().position(|have| have == entry) {
            Some(ix) => {
                next.remove(ix);
            }
            None if next.len() >= mast_proto::MAX_FALLBACK_CHAIN => return None,
            None => next.push(entry.clone()),
        },
        ChainEdit::Remove(ix) => {
            if *ix >= next.len() {
                return None;
            }
            next.remove(*ix);
        }
        ChainEdit::Up(ix) => {
            if *ix == 0 || *ix >= next.len() {
                return None;
            }
            next.swap(*ix, *ix - 1);
        }
        ChainEdit::Down(ix) => {
            if *ix + 1 >= next.len() {
                return None;
            }
            next.swap(*ix, *ix + 1);
        }
    }
    Some(next)
}

/// A chain entry as one line: `1. codex`, or `2. claude-code, claude-opus-5-5`.
pub(crate) fn fallback_chain_lines(chain: &[mast_proto::StandingRoleModel]) -> Vec<String> {
    chain
        .iter()
        .enumerate()
        .map(|(ix, entry)| match &entry.model {
            Some(model) => format!("{}. {}, {model}", ix + 1, entry.harness),
            None => format!("{}. {}", ix + 1, entry.harness),
        })
        .collect()
}

/// Lines of the Manager hand-off log, newest first, at most six: the chats
/// that have held the role in order, the current one marked.
pub(crate) fn hand_off_log_lines(role: Option<&mast_proto::StandingRole>, title_of: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let Some(role) = role else { return Vec::new() };
    role.chain
        .iter()
        .enumerate()
        .rev()
        .take(6)
        .map(|(ix, chat_id)| {
            let title = title_of(chat_id).unwrap_or_else(|| "Earlier Manager chat".to_owned());
            let current = if role.current_chat_id.as_deref() == Some(chat_id.as_str()) { " (current)" } else { "" };
            format!("{}. {title}{current}", ix + 1)
        })
        .collect()
}

/// `item_id` of the Space-root variant of the details surface.
pub(crate) const SPACE_ROOT_ITEM_ID: &str = "";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DetailsEvent {
    /// The surface should close (after any discard confirmation).
    Close,
    OpenChat(String),
    OpenItem {
        space_id: String,
        item_id: String,
    },
    OpenProposals {
        space_id: String,
        item_id: String,
    },
    /// Start a Chat in this work item (Milestone 3).
    StartChat {
        space_id: String,
        item_id: String,
    },
    /// "Add issues from <project>…" on a project-linked item (the Overview
    /// opens the picker).
    AddLinearIssues {
        space_id: String,
        item_id: String,
    },
    /// Review / Fix CI of the item's PR (PR review sync), filed under it.
    StartPrReview {
        space_id: String,
        item_id: String,
        action: mast_proto::PrReviewAction,
    },
    /// Associate (`Some`) or disassociate (`None`) a Chat. The Outline sends
    /// it like its own Chat moves: applied at once, with its Undo toast when
    /// the Chat's effective instructions change.
    ReassociateChat {
        space_id: String,
        chat_id: String,
        work_item_id: Option<String>,
    },
    /// Project templates: "New from blueprint…" for this Space (the Outline
    /// asks for the title and creates the project).
    NewFromTemplate {
        space_id: String,
        template_id: Option<String>,
    },
    /// A short result for the Outline's notice line (an error card when
    /// `error`; its first line is the title).
    Notice {
        text: String,
        error: bool,
    },
}

/// A parsed external-reference URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedReference {
    pub provider: String,
    pub reference_type: String,
    pub external_id: String,
    pub url: String,
}

/// Recognize GitHub PRs/issues and Linear issues; any other http(s) URL is
/// a plain web link. `None` for non-URLs.
pub(crate) fn parse_reference(raw: &str) -> Option<ParsedReference> {
    let url = raw.trim();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    if rest.is_empty() || url.chars().count() > mast_proto::limits::MAX_REFERENCE_URL_CHARS {
        return None;
    }
    let parts: Vec<&str> = rest
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .split('/')
        .collect();
    let make = |provider: &str, kind: &str, id: String| ParsedReference {
        provider: provider.to_string(),
        reference_type: kind.to_string(),
        external_id: id,
        url: url.to_string(),
    };
    match parts.as_slice() {
        [
            "github.com",
            owner,
            repo,
            kind @ ("pull" | "issues"),
            number,
            ..,
        ] if number.chars().all(|c| c.is_ascii_digit()) => {
            let reference_type = if *kind == "pull" {
                "pullRequest"
            } else {
                "issue"
            };
            Some(make(
                "github",
                reference_type,
                format!("{owner}/{repo}#{number}"),
            ))
        }
        ["linear.app", _, "issue", id, ..] => Some(make("linear", "issue", id.to_uppercase())),
        ["linear.app", _, "project", slug, ..] => Some(make("linear", "project", slug.to_string())),
        _ => Some(make("web", "link", url.to_string())),
    }
}

fn inventory_with_owner_error(mut value: serde_json::Value, error: &str) -> serde_json::Value {
    if let Some(items) = value.get_mut("pending").and_then(|p| p.as_array_mut()) {
        items.push(format!("Owner unavailable: {error}").into());
    }
    value
}

fn inventory_from_read_reply(reply: serde_json::Value, expected_project: &str) -> Result<serde_json::Value, String> {
    let value = reply.get("inventory").ok_or("Invalid documentation inventory reply")?;
    if value.is_null() { return Ok(serde_json::Value::Null); }
    let inventory: mast_proto::project_document_inventory::DocumentationInventory = serde_json::from_value(value.clone())
        .map_err(|_| "Invalid documentation inventory reply")?;
    if inventory.project_id != expected_project || [&inventory.project_id, &inventory.task_id, &inventory.destination_id, &inventory.owner_device_id].iter().any(|id| id.trim().is_empty())
        || inventory.artifacts.iter().any(|item| item.id.trim().is_empty() || item.owner_item_id.trim().is_empty())
    {
        return Err("Invalid documentation inventory reply".into());
    }
    Ok(value.clone())
}

/// How a queue entry reads in the compact queue list. This view has no pull
/// request cache, so a linked PR it cannot see points at the Tracker instead
/// of claiming a lookup is in progress.
fn queue_state_label(entry: &mast_proto::QueueEntry) -> String {
    use mast_proto::QueueEntryState;
    match entry.state {
        QueueEntryState::Ready if entry.facts_pending => "PR status: see Tracker".into(),
        QueueEntryState::Ready => "ready".into(),
        QueueEntryState::Running => "running".into(),
        QueueEntryState::Blocked => "blocked".into(),
        QueueEntryState::Stalled => match entry.stall {
            Some(stall) => format!("stalled: {}", crate::queue_activity::stall_text(stall)),
            None => "stalled".into(),
        },
        QueueEntryState::Done => "done".into(),
        // This compact view has no pull request cache, so a wait that depends on a
        // merge cannot be told from here.
        QueueEntryState::Waiting => "waiting: see Tracker".into(),
    }
}

#[cfg(test)]
mod queue_label_tests {
    use mast_proto::{QueueEntry, QueueEntryState, QueueStall};

    fn entry(state: QueueEntryState, facts_pending: bool) -> QueueEntry {
        QueueEntry { work_item_id: "w".into(), title: "T".into(), state, facts_pending, stall: None, waiting_on: Vec::new() }
    }

    #[test]
    fn a_stalled_item_says_why() {
        let stalled = QueueEntry {
            stall: Some(QueueStall::Idle { minutes: Some(45) }),
            ..entry(QueueEntryState::Stalled, false)
        };
        assert_eq!(super::queue_state_label(&stalled), "stalled: idle 45m");
        let errored = QueueEntry { stall: Some(QueueStall::Errored), ..stalled };
        assert_eq!(super::queue_state_label(&errored), "stalled: errored");
    }

    #[test]
    fn a_linked_pr_this_view_cannot_see_points_at_the_tracker() {
        assert_eq!(super::queue_state_label(&entry(QueueEntryState::Ready, true)), "PR status: see Tracker");
        assert_eq!(super::queue_state_label(&entry(QueueEntryState::Ready, false)), "ready");
        assert_eq!(super::queue_state_label(&entry(QueueEntryState::Done, false)), "done");
    }
}

#[cfg(test)]
mod inventory_tests {
    #[test]
    fn owner_failure_keeps_pending_task_link() {
        let reservation = serde_json::json!({"taskId": "task", "observedAt": 0, "pending": ["Creation pending"]});
        let shown = super::inventory_with_owner_error(reservation, "offline");
        assert_eq!(shown["taskId"], "task");
        assert!(shown["pending"].as_array().unwrap().iter().any(|v| v == "Owner unavailable: offline"));
    }

    #[test]
    fn unexpected_read_reply_is_an_error_not_an_absent_inventory() {
        assert!(super::inventory_from_read_reply(serde_json::json!({"taskId": "legacy"}), "p").is_err());
        assert!(super::inventory_from_read_reply(serde_json::json!({"inventory": {}}), "p").is_err());
        assert!(super::inventory_from_read_reply(serde_json::json!({"inventory": {"taskId": "x", "observedAt": 0}}), "p").is_err());
        assert!(super::inventory_from_read_reply(serde_json::json!({"inventory": null}), "p").unwrap().is_null());
    }
}

pub(crate) struct WorkItemDetails {
    state: Entity<AppState>,
    shell: WeakEntity<Shell>,
    pub(crate) space_id: String,
    pub(crate) item_id: String,
    snapshot: Option<Arc<WorkOutlineSnapshot>>,
    chats: Arc<Vec<OutlineChat>>,
    focus: FocusHandle,
    title_input: Entity<ComposerInput>,
    editing_title: bool,
    description_open: bool,
    description_input: Entity<ComposerInput>,
    waiting_input: Entity<ComposerInput>,
    editing_description: bool,
    references_open: bool,
    reference_input: Entity<ComposerInput>,
    adding_reference: bool,
    associate_open: bool,
    /// In-flight mutation keys (one per field/target), so a repeat click
    /// cannot double-submit.
    in_flight: HashSet<String>,
    error: Option<String>,
    documentation_inventory: Option<serde_json::Value>,
    documentation_inventory_loading: bool,
    /// The project's documentation re-sync, as the engine last reported it
    /// (`job`, `diff`, `taskId`).
    resync: Option<serde_json::Value>,
    resync_busy: bool,
    /// Collapsed until opened (Space-root variant: open).
    pub(crate) instructions_open: bool,
    /// The one instruction being written or edited (explicit Save/Cancel).
    pub(crate) instruction_draft: Option<InstructionDraft>,
    instruction_input: Entity<ComposerInput>,
    pr_review_input: Entity<ComposerInput>,
    pr_self_review_input: Entity<ComposerInput>,
    pr_fix_ci_input: Entity<ComposerInput>,
    pr_prompts_editing: bool,
    review_agent_input: Entity<ComposerInput>,
    review_draft_model_input: Entity<ComposerInput>,
    review_gate_model_input: Entity<ComposerInput>,
    review_launch_editing: bool,
    /// The review harness being edited (`None`: Claude Code, the default).
    review_harness_draft: Option<mast_proto::HarnessId>,
    approval_rule_draft: Option<mast_proto::work_outline::ApprovalRule>,
    approval_label_input: Entity<ComposerInput>,
    approval_prefix_input: Entity<ComposerInput>,
    approval_regex_input: Entity<ComposerInput>,
    approval_cwd_input: Entity<ComposerInput>,
    approval_environment_input: Entity<ComposerInput>,
    approval_script_input: Entity<ComposerInput>,
    approval_test_input: Entity<ComposerInput>,
    approval_test_result: Option<String>,
    /// Shown with a rule draft that came from approval history: what it covers and whether it fits the request it came from.
    approval_rule_note: Option<String>,
    /// Filters the Friction list; approvals match on command, reason, outcome and rule.
    friction_search_input: Entity<ComposerInput>,
    /// `/` skill autocomplete on the instruction editor (plain
    /// "`name` skill" text, listed for this item's execution root).
    instruction_skills: Entity<SkillCompletion>,
    /// Instructions whose Chat excerpt is expanded.
    excerpts_open: HashSet<String>,
    /// Long instructions shown in full ("Show less" visible); the rest are
    /// clipped to [`details_instructions::COLLAPSED_LINES`].
    instructions_expanded: HashSet<String>,
    instructions_error: Option<String>,
    /// Effective Instructions: collapsed until opened.
    pub(crate) effective_open: bool,
    /// Execution: collapsed until opened.
    pub(crate) execution_open: bool,
    /// The open execution editor (explicit Save/Cancel).
    pub(crate) execution_draft: Option<super::execution::ExecutionDraft>,
    execution_root_input: Entity<ComposerInput>,
    /// One expected-branch input per draft binding, in binding order.
    execution_ref_inputs: Vec<Entity<ComposerInput>>,
    /// Reused across retries of the same reset.
    execution_reset_op: super::actions::OperationSlot,
    pub(crate) execution_validation: super::execution::ValidationState,
    pub(crate) execution_error: Option<String>,
    /// Milestone 4: the Space-level Required Actions list (this item's
    /// subtree, or the whole Space on the Space-root variant).
    required_actions: Entity<super::required_actions_view::RequiredActionsList>,
    /// `None` = open while something is open.
    pub(crate) required_actions_open: Option<bool>,
    /// Proposed instructions: collapsed until opened.
    pub(crate) proposals_open: bool,
    pub(crate) template_proposals_open: bool,
    pub(crate) proposal_review: Option<ProposalReview>,
    proposal_input: Entity<ComposerInput>,
    /// `/` skill autocomplete on the proposal review text.
    proposal_skills: Entity<SkillCompletion>,
    reason_input: Entity<ComposerInput>,
    pub(crate) proposal_history_open: bool,
    pub(crate) proposals_error: Option<String>,
    /// Linear integration (`details_linear.rs`).
    pub(crate) linear: linear_section::LinearDetailsState,
    /// PR review sync (`details_pr_sync.rs`).
    pub(crate) pr_sync: pr_sync_section::PrSyncDetailsState,
    /// Planning artifacts (`details_artifacts.rs`).
    pub(crate) artifacts: artifacts_section::ArtifactsDetailsState,
    /// Project templates (`details_templates.rs`).
    pub(crate) templates: templates_section::TemplatesDetailsState,
    friction: friction_section::FrictionDetailsState,
    /// The project's Manager section (`details_manager.rs`).
    manager: manager_section::ManagerState,
    /// The collapsed Swarm section of a project item (W5-T4).
    pub(crate) swarm: swarm_section::SwarmState,
    /// Space default models for the Manager and worker roles (`details_role_models.rs`).
    role_models: role_models_section::RoleModelsState,
    /// Cached model price status and the re-fetch control (`details_pricing.rs`).
    pricing: pricing_section::PricingState,
    /// Container templates: the rules editor (`details_container_template.rs`).
    pub(crate) container_template: container_template_section::ContainerTemplateState,
    template_name_input: Entity<ComposerInput>,
    _subscriptions: Vec<Subscription>,
    /// Tests run without a Shell: the artifact a row click opened.
    #[cfg(test)]
    pub(crate) captured_artifact_open: Option<String>,
    /// Tests run without a Shell: the discard confirmation lands here.
    #[cfg(test)]
    pub(crate) captured_confirm: Option<WorkOutlineConfirmRequest>,
    /// Tests run without a Shell: the drift confirmation lands here.
    #[cfg(test)]
    pub(crate) captured_drift: Option<super::command::WorkOutlineDriftRequest>,
    /// Tests run without a Shell: the folder pick lands here.
    #[cfg(test)]
    pub(crate) captured_folder_pick: Option<super::execution::ExecutionFolderPick>,
}

impl EventEmitter<DetailsEvent> for WorkItemDetails {}

impl WorkItemDetails {
    pub(crate) fn new(
        state: Entity<AppState>,
        shell: WeakEntity<Shell>,
        space_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let title_input = cx.new(|cx| {
            ComposerInput::with_context("Title", crate::composer::PALETTE_SEARCH_CONTEXT, cx)
                .with_single_line()
                .with_text_metrics(13.0, 19.0)
        });
        // The generic composer context: Enter submits, Shift+Enter breaks a line.
        let description_input = cx.new(|cx| {
            ComposerInput::new("Description", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let waiting_input = cx.new(|cx| {
            ComposerInput::with_context("YYYY-MM-DD", crate::composer::PALETTE_SEARCH_CONTEXT, cx)
                .with_single_line().with_text_metrics(12.0, 18.0)
        });
        let reference_input = cx.new(|cx| {
            ComposerInput::with_context(
                "https://github.com/… or https://linear.app/…",
                crate::composer::PALETTE_SEARCH_CONTEXT,
                cx,
            )
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
        });
        // Generic composer context: Enter saves (an explicit keystroke, like
        // the description editor), Shift+Enter breaks a line. Blur never saves.
        let instruction_input = cx.new(|cx| {
            ComposerInput::new("Instruction", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let pr_review_input = cx.new(|cx| {
            ComposerInput::new("PR review prompt", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let pr_self_review_input = cx.new(|cx| {
            ComposerInput::new("Self-review prompt", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let pr_fix_ci_input = cx.new(|cx| {
            ComposerInput::new("Fix CI prompt", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let review_agent_input = cx.new(|cx| ComposerInput::new("Agent name (optional)", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let review_draft_model_input = cx.new(|cx| ComposerInput::new("Model id (optional)", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let review_gate_model_input = cx.new(|cx| ComposerInput::new("Model id (optional)", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_label_input = cx.new(|cx| ComposerInput::new("Rule label", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_prefix_input = cx.new(|cx| ComposerInput::new("Command prefix", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_regex_input = cx.new(|cx| ComposerInput::new("Command regex (optional)", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_cwd_input = cx.new(|cx| ComposerInput::new("Absolute cwd scope (optional)", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_environment_input = cx.new(|cx| ComposerInput::new("NAME=value, one per line", cx).with_text_metrics(12.0, 18.0).with_auto_grow());
        let approval_script_input = cx.new(|cx| ComposerInput::new("Repository-relative executable (optional)", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let approval_test_input = cx.new(|cx| ComposerInput::new("Paste a command", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let friction_search_input = cx.new(|cx| ComposerInput::new("Search commands, reasons and rules", cx).with_single_line().with_text_metrics(12.0, 18.0));
        let instruction_skills = cx.new(|cx| {
            SkillCompletion::new(
                state.clone(),
                instruction_input.clone(),
                SkillInsertion::InstructionText,
                cx,
            )
            .surface("work-item-instruction")
        });
        let execution_root_input = cx.new(|cx| {
            ComposerInput::with_context(
                "/absolute/path/to/folder",
                crate::composer::PALETTE_SEARCH_CONTEXT,
                cx,
            )
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
        });
        let is_space_root = item_id == SPACE_ROOT_ITEM_ID;
        // Generic composer context (Shift+Enter breaks a line); Approve is
        // explicit (button only), blur never approves.
        let proposal_input = cx.new(|cx| {
            ComposerInput::new("Proposed instruction", cx)
                .with_text_metrics(12.5, 18.0)
                .with_auto_grow()
        });
        let proposal_skills = cx.new(|cx| {
            SkillCompletion::new(
                state.clone(),
                proposal_input.clone(),
                SkillInsertion::InstructionText,
                cx,
            )
            .surface("proposal-review")
        });
        let reason_input = cx.new(|cx| {
            ComposerInput::with_context(
                "Optional reason",
                crate::composer::PALETTE_SEARCH_CONTEXT,
                cx,
            )
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
        });
        let template_name_input = cx.new(|cx| {
            ComposerInput::with_context(
                "Blueprint name",
                crate::composer::PALETTE_SEARCH_CONTEXT,
                cx,
            )
            .with_single_line()
            .with_text_metrics(12.0, 18.0)
        });
        let (required_actions, required_actions_events) =
            Self::new_required_actions(&state, &space_id, &item_id, cx);
        required_actions.update(cx, |list, _| list.shell = Some(shell.clone()));
        let mut subscriptions = vec![
            required_actions_events,
            cx.subscribe(&reason_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.reject_proposal(cx);
                }
            }),
            cx.subscribe(&execution_root_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.save_execution(cx);
                }
            }),
            cx.subscribe(&instruction_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.save_instruction(cx);
                }
            }),
            cx.subscribe(&title_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.save_title(cx);
                }
            }),
            cx.subscribe(&description_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.save_description(cx);
                }
            }),
            cx.subscribe(&template_name_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.submit_save_template(cx);
                }
            }),
            cx.subscribe(&friction_search_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Edited) {
                    this.approval_search_edited(cx);
                }
            }),
            cx.subscribe(&reference_input, |this: &mut Self, _, event, cx| {
                if matches!(event, ComposerInputEvent::Submitted) {
                    this.add_reference(cx);
                }
            }),
        ];
        subscriptions.push(cx.observe(&state, |this: &mut Self, state, cx| {
            let state = state.read(cx);
            let accounts = state.linear.accounts.clone();
            let configured = state.linear.configured();
            if this.linear.observed_accounts != accounts || this.linear.observed_configured != configured {
                this.linear.observed_accounts = accounts;
                this.linear.observed_configured = configured;
                cx.notify();
            }
        }));
        if let Some(shell_entity) = shell.upgrade() {
            subscriptions.push(cx.observe(&shell_entity, |_, _, cx| cx.notify()));
        }
        Self {
            state,
            shell,
            space_id,
            item_id,
            snapshot: None,
            chats: Arc::default(),
            focus: cx.focus_handle(),
            title_input,
            editing_title: false,
            description_open: false,
            description_input,
            waiting_input,
            editing_description: false,
            references_open: false,
            reference_input,
            adding_reference: false,
            associate_open: false,
            in_flight: HashSet::new(),
            error: None,
            instructions_open: is_space_root,
            instruction_draft: None,
            instruction_input,
            pr_review_input,
            pr_self_review_input,
            pr_fix_ci_input,
            pr_prompts_editing: false,
            review_agent_input,
            review_draft_model_input,
            review_gate_model_input,
            review_launch_editing: false,
            review_harness_draft: None,
            approval_rule_draft: None,
            approval_label_input,
            approval_prefix_input,
            approval_regex_input,
            approval_cwd_input,
            approval_environment_input,
            approval_script_input,
            approval_test_input,
            approval_test_result: None,
            approval_rule_note: None,
            friction_search_input,
            instruction_skills,
            excerpts_open: HashSet::new(),
            instructions_expanded: HashSet::new(),
            instructions_error: None,
            effective_open: false,
            execution_open: false,
            execution_draft: None,
            execution_root_input,
            execution_ref_inputs: Vec::new(),
            execution_reset_op: Default::default(),
            execution_validation: Default::default(),
            execution_error: None,
            required_actions,
            required_actions_open: None,
            proposals_open: false,
            template_proposals_open: false,
            proposal_review: None,
            proposal_input,
            proposal_skills,
            reason_input,
            proposal_history_open: false,
            proposals_error: None,
            linear: Default::default(),
            pr_sync: Default::default(),
            artifacts: Default::default(),
            documentation_inventory: None,
            documentation_inventory_loading: false,
            resync: None,
            resync_busy: false,
            templates: Default::default(),
            friction: Default::default(),
            manager: Default::default(),
            swarm: Default::default(),
            role_models: Default::default(),
            pricing: Default::default(),
            container_template: Default::default(),
            template_name_input,
            _subscriptions: subscriptions,
            #[cfg(test)]
            captured_artifact_open: None,
            #[cfg(test)]
            captured_confirm: None,
            #[cfg(test)]
            captured_drift: None,
            #[cfg(test)]
            captured_folder_pick: None,
        }
    }

    /// The Space-root variant (edits Space-root instructions only).
    pub(crate) fn is_space_root(&self) -> bool {
        self.item_id == SPACE_ROOT_ITEM_ID
    }

    /// Fed by the Overview every frame it renders the surface.
    pub(crate) fn set_data(
        &mut self,
        snapshot: Option<Arc<WorkOutlineSnapshot>>,
        chats: Arc<Vec<OutlineChat>>,
    ) {
        self.snapshot = snapshot;
        self.chats = chats;
    }

    pub(crate) fn details_focus(&self) -> &FocusHandle {
        &self.focus
    }

    fn item(&self) -> Option<&WorkItemView> {
        self.snapshot.as_ref()?.item(&self.item_id)
    }

    /// A draft that closing would lose.
    pub(crate) fn has_unsaved_draft(&self, cx: &gpui::App) -> bool {
        if self.instruction_draft_dirty(cx)
            || self.execution_draft_dirty(cx)
            || self.proposal_review_dirty(cx)
        {
            return true;
        }
        let Some(item) = self.item() else {
            return false;
        };
        (self.editing_title && self.title_input.read(cx).text().trim() != item.title.trim())
            || (self.editing_description
                && self.description_input.read(cx).text().trim()
                    != item.description.as_deref().unwrap_or("").trim())
            || (self.adding_reference && !self.reference_input.read(cx).text().trim().is_empty())
    }

    /// Close, asking first when a draft would be lost.
    pub(crate) fn request_close(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        self.confirm_discard(cx, move |cx| {
            weak.update(cx, |_, cx| cx.emit(DetailsEvent::Close)).ok();
        });
    }

    /// Run `then` once no draft would be lost: immediately when there is
    /// none, otherwise only after the user picks Discard in the Shell's
    /// "Keep Editing / Discard" confirmation (the drafts are dropped first).
    /// Keep Editing, or no Shell to ask through, leaves the draft and does
    /// nothing. Every path that replaces or closes this surface goes here.
    pub(crate) fn confirm_discard(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut gpui::App) + 'static,
    ) {
        if !self.has_unsaved_draft(cx) {
            // Deferred: callers are mid-update of this entity and the caller's.
            cx.defer(then);
            return;
        }
        let weak = cx.entity().downgrade();
        let request = WorkOutlineConfirmRequest {
            title: "Discard unsaved changes?".into(),
            body: if self.instruction_draft_dirty(cx) {
                "Your instruction edits have not been saved.".into()
            } else if self.execution_draft_dirty(cx) {
                "Your execution configuration edits have not been saved.".into()
            } else if self.proposal_review_dirty(cx) {
                "Your edits to the proposed instruction have not been approved.".into()
            } else {
                "Your edits to this work item have not been saved.".into()
            },
            confirm_label: "Discard".into(),
            cancel_label: "Keep Editing".into(),
            destructive: true,
            on_decision: Box::new(move |confirmed, _window, cx| {
                if !confirmed {
                    return;
                }
                let discarded = weak
                    .update(cx, |this, cx| {
                        this.discard_drafts();
                        cx.notify();
                    })
                    .is_ok();
                if discarded {
                    then(cx);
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
            // No Shell (fixtures): keep the draft rather than drop it.
            drop(request);
            self.error = Some("Save or cancel your edits first".into());
            cx.notify();
        }
    }

    /// Start a title edit with `text` (tests drive drafts through this).
    #[cfg(test)]
    pub(crate) fn begin_title_draft(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_title_edit(window, cx);
        self.title_input
            .update(cx, |input, cx| input.set_text(text, cx));
    }

    /// Open the description editor (tests).
    #[cfg(test)]
    pub(crate) fn begin_description_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.description_open = true;
        self.begin_description_edit(window, cx);
    }

    /// `(input, skill autocomplete)` of the multi-line editors (tests):
    /// `"instruction"`, `"proposal"`, or `"description"` (no autocomplete).
    #[cfg(test)]
    pub(crate) fn editor(
        &self,
        which: &str,
    ) -> (Entity<ComposerInput>, Option<Entity<SkillCompletion>>) {
        match which {
            "instruction" => (
                self.instruction_input.clone(),
                Some(self.instruction_skills.clone()),
            ),
            "proposal" => (
                self.proposal_input.clone(),
                Some(self.proposal_skills.clone()),
            ),
            "description" => (self.description_input.clone(), None),
            other => panic!("no {other} editor"),
        }
    }

    fn discard_drafts(&mut self) {
        self.editing_title = false;
        self.editing_description = false;
        self.adding_reference = false;
        self.instruction_draft = None;
        self.execution_draft = None;
        self.execution_ref_inputs.clear();
        self.proposal_review = None;
    }

    // ----------------------------------------------------------------------
    // Mutations
    // ----------------------------------------------------------------------

    fn run(
        &mut self,
        key: impl Into<String>,
        task: ActionTask,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self) + 'static,
    ) {
        self.run_logged(key, task, None, cx, on_ok);
    }

    /// [`Self::run`] that also records `change` in the action log (for undo)
    /// once the engine acknowledges the request.
    pub(super) fn run_logged(
        &mut self,
        key: impl Into<String>,
        task: ActionTask,
        change: Option<super::action_log::Draft>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self) + 'static,
    ) {
        let key = key.into();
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
                    Ok(_) => {
                        if let Some(change) = change {
                            let space_id = this.space_id.clone();
                            this.state
                                .update(cx, |state, _| state.action_log.record(&space_id, change));
                        }
                        on_ok(this)
                    }
                    Err(error) => this.error = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn update_item(
        &mut self,
        key: &str,
        changes: WorkItemChanges,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self) + 'static,
    ) {
        let change = self.snapshot.as_deref().and_then(|snapshot| {
            super::action_log::update_entry(snapshot, &self.item_id, &changes, None)
        });
        let task =
            self.state
                .read(cx)
                .work_outline_actions()
                .update_work_item(UpdateWorkItemParams {
                    work_item_id: self.item_id.clone(),
                    changes,
                    operation_id: new_operation_id(),
                });
        self.run_logged(key, task, change, cx, on_ok);
    }

    /// Mark or unmark this item as a project.
    pub(crate) fn set_project(&mut self, is_project: bool, cx: &mut Context<Self>) {
        self.update_item(
            "project",
            WorkItemChanges {
                is_project: Some(is_project),
                ..Default::default()
            },
            cx,
            |_| {},
        );
    }

    fn scan_documentation(&mut self, cx: &mut Context<Self>) {
        if self.documentation_inventory_loading { return; }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.documentation_inventory_loading = true;
        let device_id = self.snapshot.as_ref().and_then(|snapshot| snapshot.execution_space.as_ref()).map(|space| space.device_id.clone()).filter(|id| !id.is_empty());
        let device_available = device_id.is_some();
        let params = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id, "targetDeviceId": device_id});
        let local_params = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id});
        let expected_project = self.item_id.clone();
        cx.spawn(async move |this, cx| {
            let read = engine.client().call_as::<serde_json::Value>(mast_rpc::methods::READ_PROJECT_DOCUMENT_INVENTORY, local_params).await
                .map_err(|e| e.to_string()).and_then(|reply| inventory_from_read_reply(reply, &expected_project));
            let result = match read {
                Ok(value) if (value.is_null() || value["observedAt"].as_i64() == Some(0)) && device_available => {
                    let mut scan = params;
                    scan["scan"] = true.into();
                    match engine.client().call_as::<serde_json::Value>(mast_rpc::methods::PROJECT_DOCUMENT_INVENTORY, scan).await {
                        Ok(completed) => Ok(completed),
                        Err(error) if !value.is_null() => Ok(inventory_with_owner_error(value, &error.to_string())),
                        Err(error) => Err(error.to_string()),
                    }
                }
                Ok(value) if value.is_null() => Err("Project owner unavailable; inventory is pending".to_owned()),
                result => result,
            };
            this.update(cx, |this, cx| {
                this.documentation_inventory_loading = false;
                match result {
                    Ok(value) => this.documentation_inventory = Some(value),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn set_preview_resync(&mut self, resync: serde_json::Value, cx: &mut Context<Self>) {
        self.resync = Some(resync);
        cx.notify();
    }

    fn resync_status_of(&self) -> &str {
        self.resync.as_ref().and_then(|value| value["job"]["status"].as_str()).unwrap_or("idle")
    }

    /// The re-sync button. With a job already running or awaiting review it
    /// only opens that job; otherwise it makes sure the inventory exists and
    /// starts one. The engine answers a repeated start with the same job.
    fn start_resync(&mut self, cx: &mut Context<Self>) {
        if self.resync_busy { return; }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.resync_busy = true;
        let owner = self.snapshot.as_ref().and_then(|snapshot| snapshot.execution_space.as_ref()).map(|space| space.device_id.clone()).filter(|id| !id.is_empty());
        let local = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id, "action": "status"});
        let scan = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id, "targetDeviceId": owner, "scan": true});
        let start = serde_json::json!({"spaceId": self.space_id, "projectId": self.item_id, "targetDeviceId": owner, "action": "start"});
        cx.spawn(async move |this, cx| {
            let client = engine.client();
            let status = client.call_as::<serde_json::Value>(mast_rpc::methods::PROJECT_RESYNC, local).await;
            let result = match status {
                Ok(saved) if saved["job"]["status"].as_str() == Some("readyForReview") => Ok(saved),
                _ => match client.call_as::<serde_json::Value>(mast_rpc::methods::PROJECT_DOCUMENT_INVENTORY, scan).await {
                    Ok(_) => client.call_as::<serde_json::Value>(mast_rpc::methods::PROJECT_RESYNC, start).await.map_err(|e| e.to_string()),
                    Err(error) => Err(error.to_string()),
                },
            };
            this.update(cx, |this, cx| {
                this.resync_busy = false;
                match result {
                    Ok(value) => this.resync = Some(value),
                    Err(error) => {
                        // The old review may no longer be valid; start over from the saved state.
                        this.resync = None;
                        this.error = Some(error);
                    }
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    /// Approve or decline exactly the proposal on screen.
    fn answer_resync(&mut self, approve: bool, proposal_hash: String, cx: &mut Context<Self>) {
        if self.resync_busy { return; }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some("Engine not connected".into());
            cx.notify();
            return;
        };
        self.resync_busy = true;
        let owner = self.snapshot.as_ref().and_then(|snapshot| snapshot.execution_space.as_ref()).map(|space| space.device_id.clone()).filter(|id| !id.is_empty());
        let params = serde_json::json!({
            "spaceId": self.space_id, "projectId": self.item_id, "targetDeviceId": owner,
            "action": if approve { "approve" } else { "decline" }, "proposalHash": proposal_hash,
        });
        cx.spawn(async move |this, cx| {
            let result = engine.client().call_as::<serde_json::Value>(mast_rpc::methods::PROJECT_RESYNC, params).await.map_err(|e| e.to_string());
            this.update(cx, |this, cx| {
                this.resync_busy = false;
                match result {
                    Ok(value) => this.resync = Some(value),
                    Err(error) => {
                        // The old review may no longer be valid; start over from the saved state.
                        this.resync = None;
                        this.error = Some(error);
                    }
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    /// The re-sync result under the inventory: the job's state and, when a
    /// change awaits review, its summary, evidence and diff with Apply and
    /// Decline.
    fn render_resync(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let resync = self.resync.as_ref()?;
        let job = resync.get("job").filter(|job| !job.is_null())?;
        let status = job["status"].as_str().unwrap_or("idle");
        let headline = match status {
            "checking" => "Checking documents…".to_owned(),
            "aligned" if resync["coverageComplete"].as_bool() == Some(true) => "Already aligned".to_owned(),
            "aligned" => "No change proposed. Some sources were not inspected, so this is not an all-clear.".to_owned(),
            "readyForReview" => "Ready for review".to_owned(),
            "needsDecision" => "Needs your decision. Answer in Needs You; the plan is unchanged until you apply a proposed edit.".to_owned(),
            "applying" => match job["failure"].as_str().filter(|text| !text.is_empty()) {
                Some(failure) => format!("Applying the reviewed change: {failure}"),
                None => "Applying the reviewed change…".to_owned(),
            },
            "applied" => format!("Applied as revision {}", job["appliedRevision"].as_u64().unwrap_or(0)),
            "declined" => "Declined. Nothing was changed.".to_owned(),
            "failed" => format!("Not applied: {}", job["failure"].as_str().unwrap_or("The re-sync failed")),
            _ => return None,
        };
        let mut section = crate::components::outline_detail_section(theme)
            .debug_selector(|| "project-resync".into())
            .child(crate::components::outline_list_heading("Re-sync documentation".into(), theme))
            .child(crate::components::outline_secondary_text(headline, theme));
        if matches!(status, "readyForReview" | "needsDecision") {
            for question in job["questions"].as_array().into_iter().flatten() {
                if let Some(text) = question["text"].as_str().filter(|text| !text.is_empty()) {
                    section = section.child(crate::components::outline_secondary_text(format!("Question: {text}"), theme));
                }
                for source in question["sources"].as_array().into_iter().flatten().filter_map(|source| source.as_str()) {
                    section = section.child(crate::components::outline_secondary_text(format!("Source: {source}"), theme));
                }
            }
        }
        if status != "readyForReview" {
            return Some(section);
        }
        if let Some(summary) = job["summary"].as_str().filter(|text| !text.is_empty()) {
            section = section.child(crate::components::outline_secondary_text(summary.to_owned(), theme));
        }
        for line in job["evidence"].as_array().into_iter().flatten().filter_map(|line| line.as_str()) {
            section = section.child(crate::components::outline_secondary_text(format!("Evidence: {line}"), theme));
        }
        let (shown, hidden) = fold_resync_diff(resync["diff"].as_array().map(Vec::as_slice).unwrap_or(&[]));
        for (mark, text) in &shown {
            section = section.child(crate::components::outline_secondary_text(format!("{mark}{text}"), theme));
        }
        if hidden > 0 {
            // Never offer Apply for a change the reader cannot see in full.
            section = section.child(crate::components::outline_secondary_text(format!("{hidden} more lines are not shown, so this change cannot be applied from here. Decline it or edit the plan directly."), theme));
        }
        if let Some(hash) = job["proposalHash"].as_str().map(str::to_owned) {
            let decline_hash = hash.clone();
            if hidden == 0 {
                section = section.child(crate::work_outline::hints::details_button("project-resync-apply", "Apply this change", theme)
                    .debug_selector(|| "project-resync-apply".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.answer_resync(true, hash.clone(), cx))));
            }
            section = section
                .child(crate::work_outline::hints::details_button("project-resync-decline", "Decline", theme)
                    .debug_selector(|| "project-resync-decline".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.answer_resync(false, decline_hash.clone(), cx))));
        }
        Some(section)
    }

    /// Choose (or clear) the project's worker destination.
    pub(crate) fn set_worker_destination(
        &mut self,
        destination: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.update_item(
            "worker-destination",
            WorkItemChanges {
                worker_destination: match destination {
                    Some(id) => FieldPatch::Set(id),
                    None => FieldPatch::Clear,
                },
                ..Default::default()
            },
            cx,
            |_| {},
        );
    }

    /// Add, move or remove `item_id` in its project's work queue.
    fn set_queue(
        &mut self,
        item_id: String,
        change: mast_proto::QueueChange,
        cx: &mut Context<Self>,
    ) {
        let task = self.state.read(cx).work_outline_actions().set_queue_position(
            mast_proto::SetQueuePositionParams {
                work_item_id: item_id.clone(),
                change,
                operation_id: new_operation_id(),
            },
        );
        self.run_logged(format!("queue-{item_id}"), task, None, cx, |_| {});
    }

    fn set_queue_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        let task = self.state.read(cx).work_outline_actions().set_queue_paused(
            mast_proto::SetQueuePausedParams {
                by: None,
                reason: None,
                work_item_id: self.item_id.clone(),
                paused,
                operation_id: new_operation_id(),
            },
        );
        self.run_logged("queue-paused", task, None, cx, |_| {});
    }

    /// "Work queue": on a project, its ordered queue (the Manager starts the
    /// next ready item); on an item inside a project, add it to that queue.
    fn render_queue_section(
        &self,
        item: &WorkItemView,
        snapshot: &mast_proto::WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        use mast_proto::{QueueChange, QueueEntryState, WorkOutlinePlacement};
        let heading = || crate::components::outline_list_heading("Work queue".into(), theme);
        if !item.is_project {
            let project = snapshot.project_root(&item.id)?;
            let queued = item.queue_order_key.is_some();
            let id = item.id.clone();
            let label = if queued { "Remove from project queue" } else { "Add to project queue" };
            return Some(
                crate::components::outline_detail_section(theme).child(
                    crate::components::outline_detail_row(theme)
                        .child(heading())
                        .child(
                            crate::work_outline::hints::details_button("work-item-queue-toggle", label, theme)
                                .debug_selector(|| "work-item-queue-toggle".into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let change = if queued {
                                        QueueChange::Remove
                                    } else {
                                        QueueChange::Place { placement: WorkOutlinePlacement::Last }
                                    };
                                    this.set_queue(id.clone(), change, cx)
                                })),
                        ),
                ).child(crate::components::outline_secondary_text(
                    format!("Queued work is handed to the Manager of {}.", project.title),
                    theme,
                )),
            );
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        // This compact view has no pull request cache; the Tracker shows the
        // order with merged PRs applied. A queued item with a linked PR is
        // labelled as such here rather than guessed at.
        let queue = {
            let state = self.state.read(cx);
            let chats = crate::queue_activity::chat_activity_lookup(&state.chats, &state.sessions);
            snapshot.work_queue(&item.id, now, &|_| Default::default(), &chats)
        };
        let paused = item.queue_paused;
        let mut section = crate::components::outline_detail_section(theme).child(
            crate::components::outline_detail_row(theme)
                .child(heading())
                .child(
                    crate::work_outline::hints::details_button(
                        "work-queue-pause-toggle",
                        if paused { "Resume auto-start" } else { "Pause auto-start" },
                        theme,
                    )
                    .debug_selector(|| "work-queue-pause-toggle".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_queue_paused(!paused, cx))),
                ),
        );
        if paused {
            section = section.child(crate::components::outline_secondary_text(
                "Auto-start is paused: the Manager is not offered queued work. A running worker continues.".into(),
                theme,
            ));
            if let Some(note) = item.queue_pause.as_ref() {
                section = section.child(
                    crate::components::outline_secondary_text(crate::queue_activity::pause_note_text(note), theme)
                        .debug_selector(|| "work-queue-pause-note".into()),
                );
            }
        }
        if queue.is_empty() {
            return Some(section.child(crate::components::outline_secondary_text(
                "Nothing queued. Open an item in this project and choose Add to project queue; the Manager starts it, and starts itself if it is not running.".into(),
                theme,
            )));
        }
        // Up and Down skip finished entries: the registry only places an item
        // relative to queued items that are still live.
        let ids: Vec<String> = queue
            .iter()
            .filter(|entry| entry.state != QueueEntryState::Done)
            .map(|entry| entry.work_item_id.clone())
            .collect();
        for (ix, entry) in queue.iter().enumerate() {
            let state = queue_state_label(entry);
            let id = entry.work_item_id.clone();
            let live_ix = ids.iter().position(|other| *other == id);
            let up_to = live_ix.and_then(|i| i.checked_sub(1)).map(|i| ids[i].clone());
            let down_to = live_ix.and_then(|i| ids.get(i + 1)).cloned();
            let (up_id, down_id, remove_id) = (id.clone(), id.clone(), id.clone());
            section = section.child(
                crate::components::outline_detail_row(theme)
                    .child(crate::components::outline_detail_row_text(
                        format!("{}. {} \u{2014} {state}", ix + 1, entry.title),
                        theme,
                    ))
                    .when(live_ix.is_some(), |row| {
                        row.child(
                            crate::work_outline::hints::details_button(("work-queue-up", ix), "Up", theme)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(anchor) = up_to.clone() {
                                        this.set_queue(
                                            up_id.clone(),
                                            QueueChange::Place {
                                                placement: WorkOutlinePlacement::Before { sibling_work_item_id: anchor },
                                            },
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(
                            crate::work_outline::hints::details_button(("work-queue-down", ix), "Down", theme)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(anchor) = down_to.clone() {
                                        this.set_queue(
                                            down_id.clone(),
                                            QueueChange::Place {
                                                placement: WorkOutlinePlacement::After { sibling_work_item_id: anchor },
                                            },
                                            cx,
                                        );
                                    }
                                })),
                        )
                    })
                    .child(
                        crate::work_outline::hints::details_button(("work-queue-remove", ix), "Remove", theme)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_queue(remove_id.clone(), QueueChange::Remove, cx)
                            })),
                    ),
            );
        }
        Some(section)
    }

    /// "Project": whether the item is one, and which child gets the workers
    /// agents create without naming a parent (e.g. "Tickets").
    fn render_project_section(
        &self,
        item: &WorkItemView,
        snapshot: &mast_proto::WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_project = item.is_project;
        let mut section = crate::components::outline_detail_section(theme).child(
            crate::components::outline_detail_row(theme)
                .child(crate::components::outline_list_heading("Project".into(), theme))
                .child(
                    crate::work_outline::hints::details_button(
                        "work-item-project-toggle",
                        if is_project {
                            "Not a project"
                        } else {
                            "Mark as project"
                        },
                        theme,
                    )
                    .debug_selector(|| "work-item-project-toggle".into())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_project(!is_project, cx))),
                )
                .when(!is_project, |row| {
                    row.child(
                        crate::work_outline::hints::details_button(
                            "work-item-convert-project",
                            "Convert to project\u{2026}",
                            theme,
                        )
                        .debug_selector(|| "work-item-convert-project".into())
                        .on_click(cx.listener(|this, _, _, cx| this.begin_convert(cx))),
                    )
                })
                .child(
                    crate::work_outline::hints::details_button(
                        "work-item-save-template",
                        "Save as blueprint\u{2026}",
                        theme,
                    )
                    .debug_selector(|| "work-item-save-template".into())
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_save_template(window, cx)),
                    ),
                ),
        );
        for element in self.render_convert(item, theme, cx) {
            section = section.child(element);
        }
        // Any item can be saved as a template; the prompt shows here.
        for element in self.render_save_template(item, theme, cx) {
            section = section.child(element);
        }
        if !is_project {
            return section.child(
                crate::components::outline_secondary_text("Chats inside a project can create and read items anywhere in it.".into(), theme),
            );
        }
        for element in self.render_template_review(item, theme, cx) {
            section = section.child(element);
        }
        section = section.child(self.render_manager_section(snapshot, theme, cx));
        let current = item.worker_destination_id.clone();
        let mut buttons = div().flex().flex_wrap().gap(px(4.0));
        for (ix, child_id) in item.child_ids.iter().take(12).enumerate() {
            let Some(child) = snapshot.item(child_id) else {
                continue;
            };
            let selected = current.as_deref() == Some(child_id.as_str());
            let id = child_id.clone();
            buttons = buttons.child(
                crate::components::outline_destination_choice(ix, child.title.clone(), selected, theme)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let next = (!selected).then(|| id.clone());
                        this.set_worker_destination(next, cx)
                    })),
            );
        }
        section = section
            .child(
                crate::components::outline_secondary_text("Worker destination: where workers created by chats on this project go.".into(), theme),
            )
            .child(buttons);
        section
    }

    fn begin_title_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .item()
            .map(|item| item.title.clone())
            .unwrap_or_default();
        self.editing_title = true;
        self.title_input
            .update(cx, |input, cx| input.set_text(title, cx));
        let handle = self.title_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn save_title(&mut self, cx: &mut Context<Self>) {
        let title: String = self
            .title_input
            .read(cx)
            .text()
            .trim()
            .chars()
            .take(mast_proto::limits::MAX_TITLE_CHARS)
            .collect();
        if title.is_empty() || self.item().is_some_and(|item| item.title == title) {
            self.editing_title = false;
            cx.notify();
            return;
        }
        self.update_item(
            "title",
            WorkItemChanges {
                title: Some(title),
                ..Default::default()
            },
            cx,
            |this| this.editing_title = false,
        );
    }

    fn begin_description_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self
            .item()
            .and_then(|item| item.description.clone())
            .unwrap_or_default();
        self.editing_description = true;
        self.description_input
            .update(cx, |input, cx| input.set_text(text, cx));
        let handle = self.description_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn save_description(&mut self, cx: &mut Context<Self>) {
        let text: String = self
            .description_input
            .read(cx)
            .text()
            .trim()
            .chars()
            .take(mast_proto::limits::MAX_DESCRIPTION_CHARS)
            .collect();
        let patch = if text.is_empty() {
            FieldPatch::Clear
        } else {
            FieldPatch::Set(text)
        };
        self.update_item(
            "description",
            WorkItemChanges {
                description: patch,
                ..Default::default()
            },
            cx,
            |this| this.editing_description = false,
        );
    }

    pub(crate) fn set_status(&mut self, status: WorkItemStatus, cx: &mut Context<Self>) {
        // Re-completing an item that gained a request is gated too.
        let open = self
            .item()
            .is_some_and(|item| item.rollup.unresolved_user_action_count > 0);
        // A person completing an item an agent completed takes the completion over.
        let take_over = |item: &mast_proto::WorkItemView| {
            status == WorkItemStatus::Completed
                && item.status == WorkItemStatus::Completed
                && !item.completed_by.as_ref().is_some_and(|by| by.kind == mast_proto::WorkOutlineActorKind::User)
        };
        if self.item().is_some_and(|item| {
            item.status == status && !(open && status == WorkItemStatus::Completed) && !take_over(item)
        }) {
            return;
        }
        if status == WorkItemStatus::Completed {
            self.request_completion(cx);
            return;
        }
        self.update_item(
            "status",
            WorkItemChanges {
                status: Some(status),
                ..Default::default()
            },
            cx,
            |_| {},
        );
    }

    fn set_waiting_until(&mut self, until: Option<i64>, cx: &mut Context<Self>) {
        self.update_item("waiting", WorkItemChanges {
            waiting_until: until.map_or(FieldPatch::Clear, FieldPatch::Set),
            waiting_reason: if until.is_none() { FieldPatch::Clear } else { FieldPatch::Unchanged },
            ..Default::default()
        }, cx, |_| {});
    }

    fn save_waiting_date(&mut self, cx: &mut Context<Self>) {
        use chrono::TimeZone;
        let text = self.waiting_input.read(cx).text().trim().to_owned();
        let until = chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok()
            .and_then(|date| date.and_hms_opt(9, 0, 0))
            .and_then(|date| chrono::Local.from_local_datetime(&date).single())
            .map(|date| date.timestamp_millis());
        if let Some(until) = until { self.set_waiting_until(Some(until), cx); }
        else { self.error = Some("Enter a date as YYYY-MM-DD".into()); cx.notify(); }
    }

    pub(crate) fn disassociate(&mut self, chat_id: String, cx: &mut Context<Self>) {
        cx.emit(DetailsEvent::ReassociateChat {
            space_id: self.space_id.clone(),
            chat_id,
            work_item_id: None,
        });
    }

    fn associate(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.associate_open = false;
        cx.emit(DetailsEvent::ReassociateChat {
            space_id: self.space_id.clone(),
            chat_id,
            work_item_id: Some(self.item_id.clone()),
        });
        cx.notify();
    }

    fn add_reference(&mut self, cx: &mut Context<Self>) {
        let raw = self.reference_input.read(cx).text().to_string();
        let Some(parsed) = parse_reference(&raw) else {
            self.error = Some("Enter an http(s) URL".into());
            cx.notify();
            return;
        };
        let Some(parsed) = self.linear_gate_reference(parsed, cx) else {
            return;
        };
        let change = self.snapshot.as_deref().map(|snapshot| {
            super::action_log::link_entry(
                snapshot,
                super::action_log::ReferenceData {
                    work_item_id: self.item_id.clone(),
                    provider: parsed.provider.clone(),
                    reference_type: parsed.reference_type.clone(),
                    external_id: parsed.external_id.clone(),
                    url: parsed.url.clone(),
                    cached_title: None,
                },
                None,
            )
        });
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .create_external_reference(CreateWorkItemExternalReferenceParams {
                work_item_id: self.item_id.clone(),
                provider: parsed.provider,
                reference_type: parsed.reference_type,
                external_id: parsed.external_id,
                url: parsed.url,
                cached_title: None,
                operation_id: new_operation_id(),
            });
        let input = self.reference_input.clone();
        self.run_logged("reference:add", task, change, cx, move |this| {
            this.adding_reference = false;
            let _ = input;
        });
    }

    fn remove_reference(&mut self, reference_id: String, cx: &mut Context<Self>) {
        let change = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| super::action_log::unlink_entry(snapshot, &reference_id, None));
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .remove_external_reference(RemoveWorkItemExternalReferenceParams {
                reference_id: reference_id.clone(),
                operation_id: new_operation_id(),
            });
        self.run_logged(
            format!("reference:{reference_id}"),
            task,
            change,
            cx,
            |_| {},
        );
    }

    fn open_reference(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .shell
            .update(cx, |shell, cx| {
                shell.open_work_item_reference(&url, window, cx)
            })
            .is_err()
        {
            cx.open_url(&url);
        }
    }

    /// "Archive…": the Shell's archive confirmation, which for an item with
    /// descendants makes the user choose between archiving the subtree and
    /// moving the descendants to another parent (never an implicit default).
    pub(crate) fn request_archive(&mut self, cx: &mut Context<Self>) {
        let (Some(item), Some(snapshot)) = (self.item().cloned(), self.snapshot.clone()) else {
            return;
        };
        let descendant_count = model::descendants(&snapshot, &item.id).len();
        // Valid new parents: the Space root and every live item outside the
        // archived subtree, labeled with their path; the current parent
        // first so it is preselected.
        let mut parents: Vec<WorkOutlineParentChoice> =
            model::destinations(&snapshot, Some(&item.id))
                .into_iter()
                .map(|dest| WorkOutlineParentChoice {
                    label: match &dest.item_id {
                        Some(id) => model::path_label(
                            model::item_path(&snapshot, id)
                                .iter()
                                .map(|item| item.title.as_str()),
                        ),
                        None => "Top level".to_string(),
                    }
                    .into(),
                    work_item_id: dest.item_id,
                })
                .collect();
        if let Some(ix) = parents
            .iter()
            .position(|choice| choice.work_item_id == item.parent_work_item_id)
        {
            let current = parents.remove(ix);
            parents.insert(0, current);
        }
        let weak = cx.entity().downgrade();
        let request = WorkOutlineArchiveRequest {
            item_title: item.title.clone().into(),
            descendant_count,
            parents,
            on_decision: Box::new(move |policy, _window, cx| {
                let Some(policy) = policy else {
                    return;
                };
                weak.update(cx, |this, cx| {
                    let change = this.snapshot.as_deref().and_then(|snapshot| {
                        super::action_log::archive_entry(snapshot, &this.item_id, &policy, None)
                    });
                    let task = this
                        .state
                        .read(cx)
                        .work_outline_actions()
                        .archive_work_item(ArchiveWorkItemParams {
                            work_item_id: this.item_id.clone(),
                            descendant_archive_policy: policy,
                            operation_id: new_operation_id(),
                        });
                    this.run_logged("archive", task, change, cx, |_| {});
                })
                .ok();
            }),
        };
        if self
            .shell
            .update(cx, |shell, cx| {
                shell.open_work_outline_archive_confirm(request, cx)
            })
            .is_err()
        {
            self.error = Some("Archive needs the app window".into());
            cx.notify();
        }
    }

    pub(crate) fn restore(&mut self, cx: &mut Context<Self>) {
        let change = self
            .snapshot
            .as_deref()
            .and_then(|snapshot| super::action_log::restore_entry(snapshot, &self.item_id, None));
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .restore_work_item(RestoreWorkItemParams {
                work_item_id: self.item_id.clone(),
                operation_id: new_operation_id(),
            });
        self.run_logged("archive", task, change, cx, |_| {});
    }

    // ----------------------------------------------------------------------
    // Rendering
    // ----------------------------------------------------------------------

    /// Point the editors' skill lists at this item's resolved execution root
    /// (the Space root's on the Space-root variant), whatever Chat the
    /// composer shows (instructions are harness-agnostic). Cheap when
    /// nothing changed; runs every render so a snapshot or configuration
    /// change re-targets an open list.
    fn sync_skill_sources(&self, cx: &mut Context<Self>) {
        if self.instruction_draft.is_none() && self.proposal_review.is_none() {
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        let (space_path, space_device) = self
            .state
            .read(cx)
            .space_row(&self.space_id)
            .map(|space| (space.path.clone(), space.device_id.clone()))
            .unwrap_or_default();
        let source = SkillSource::for_outline_scope(
            &snapshot,
            &self.space_id,
            Some(self.item_id.as_str()),
            &space_path,
            &space_device,
        );
        for skills in [&self.instruction_skills, &self.proposal_skills] {
            let source = source.clone();
            skills.update(cx, |skills, cx| skills.set_source(source, cx));
        }
    }

    /// [`Self::input_frame`] for a multi-line editor with `/` skill
    /// autocomplete: the frame anchors the popup and grows with the input
    /// (no height cap of its own, which would clip the input's last rows).
    fn editor_frame(
        input: &Entity<ComposerInput>,
        skills: &Entity<SkillCompletion>,
        selector: &'static str,
        theme: &Theme,
    ) -> gpui::Div {
        crate::components::outline_input_frame(input, theme)
            .relative()
            .debug_selector(move || selector.into())
            .child(skills.clone())
    }


}

/// Changed lines with up to three unchanged lines of context around each
/// change, and how many displayed lines were cut by the cap. Long unchanged
/// runs fold to nothing, so the cap applies to what actually differs.
fn fold_resync_diff(diff: &[serde_json::Value]) -> (Vec<(&'static str, String)>, usize) {
    const CONTEXT: usize = 3;
    const MAX_SHOWN: usize = 600;
    let kinds: Vec<&str> = diff.iter().map(|line| line["kind"].as_str().unwrap_or("same")).collect();
    let mut keep = vec![false; diff.len()];
    for (index, kind) in kinds.iter().enumerate() {
        if *kind == "added" || *kind == "removed" {
            let (from, to) = (index.saturating_sub(CONTEXT), (index + CONTEXT + 1).min(diff.len()));
            keep[from..to].iter_mut().for_each(|slot| *slot = true);
        }
    }
    let mut shown = Vec::new();
    let mut hidden = 0;
    let mut gap = false;
    for (index, line) in diff.iter().enumerate() {
        if !keep[index] {
            gap = true;
            continue;
        }
        if shown.len() + usize::from(gap && !shown.is_empty()) >= MAX_SHOWN {
            hidden += 1;
            continue;
        }
        if gap && !shown.is_empty() {
            shown.push(("  ", "…".to_owned()));
        }
        gap = false;
        let mark = match kinds[index] {
            "added" => "+ ",
            "removed" => "- ",
            _ => "  ",
        };
        shown.push((mark, line["text"].as_str().unwrap_or("").to_owned()));
    }
    (shown, hidden)
}

impl Render for WorkItemDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        self.sync_skill_sources(cx);
        let shell_frame = crate::components::outline_details_frame(&theme)
            .track_focus(&self.focus)
            .children(crate::ui_style::help_card("item-details", "Use item details to manage instructions, references, and work status.", &theme, cx))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                if this.instruction_draft.is_some() {
                    if this.instruction_draft_dirty(cx) {
                        this.confirm_discard(cx, |_| {});
                    } else {
                        this.instruction_draft = None;
                    }
                } else if this.proposal_review.is_some() {
                    if this.proposal_review_dirty(cx) {
                        this.confirm_discard(cx, |_| {});
                    } else {
                        this.cancel_proposal_review(cx);
                    }
                } else if this.execution_draft.is_some() {
                    if this.execution_draft_dirty(cx) {
                        this.confirm_discard(cx, |_| {});
                    } else {
                        this.cancel_execution(cx);
                    }
                } else if this.editing_title {
                    this.editing_title = false;
                } else if this.editing_description {
                    this.editing_description = false;
                } else if this.adding_reference {
                    this.adding_reference = false;
                } else {
                    this.request_close(cx);
                }
                window.focus(&this.focus, cx);
                cx.stop_propagation();
                cx.notify();
            }));
        let close = crate::components::outline_details_close(&theme)
            .on_click(cx.listener(|this, _, _, cx| this.request_close(cx)));
        if self.is_space_root() {
            return self.render_space_root(shell_frame, close, &theme, cx);
        }
        let Some(item) = self.item().cloned() else {
            return shell_frame
                .child(div().flex().justify_end().p(px(8.0)).child(close))
                .child(
                    crate::components::outline_detail_text(if self.snapshot.is_some() { "This work item no longer exists." } else { "Loading…" }.into(), 12.0, theme.text_muted, &theme).px(px(16.0)),
                );
        };
        let snapshot = self.snapshot.clone().expect("item implies snapshot");

        // Breadcrumbs: ancestors are links.
        let path = model::item_path(&snapshot, &item.id);
        let root_space = self.space_id.clone();
        let root_crumb = [
            div()
                .id("work-item-crumb-space-root")
                .debug_selector(|| "work-item-crumb-space-root".into())
                .flex_shrink_0()
                .cursor_pointer()
                .hover(|el| el.text_color(theme.text))
                .child("Space root")
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(DetailsEvent::OpenItem {
                        space_id: root_space.clone(),
                        item_id: SPACE_ROOT_ITEM_ID.into(),
                    })
                }))
                .into_any_element(),
            div().flex_none().child("›").into_any_element(),
        ];
        let crumbs = root_crumb
            .into_iter()
            .chain(
                path.iter()
                    .take(path.len().saturating_sub(1))
                    .enumerate()
                    .flat_map(|(ix, ancestor)| {
                        let space_id = self.space_id.clone();
                        let item_id = ancestor.id.clone();
                        [
                            div()
                                .id(("work-item-crumb", ix))
                                .flex_shrink_0()
                                .max_w(px(140.0))
                                .truncate()
                                .cursor_pointer()
                                .hover(|el| el.text_color(theme.text))
                                .child(SharedString::from(ancestor.title.clone()))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(DetailsEvent::OpenItem {
                                        space_id: space_id.clone(),
                                        item_id: item_id.clone(),
                                    })
                                }))
                                .into_any_element(),
                            div().flex_none().child("›").into_any_element(),
                        ]
                    }),
            )
            .collect::<Vec<AnyElement>>();
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(14.0))
            .pt(px(10.0))
            .child(
                crate::components::outline_breadcrumbs(&theme)
                    .children(crumbs),
            )
            .children(crate::components::outline_panel_marks(&theme))
            .child(close);

        let title: AnyElement = if self.editing_title {
            div()
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "enter" {
                        this.save_title(cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }))
                .child(crate::components::outline_input_frame(&self.title_input, &theme))
                .into_any_element()
        } else {
            crate::components::outline_details_title(item.title.clone(), &theme)
                .on_click(cx.listener(|this, _, window, cx| this.begin_title_edit(window, cx)))
                .into_any_element()
        };

        let price_chip = self.render_price_chip(&theme, cx);
        // Status: base picker, effective state when an action is required.
        let status_pills = [
            WorkItemStatus::Pending,
            WorkItemStatus::Active,
            WorkItemStatus::Completed,
        ]
        .into_iter()
        .map(|status| {
            let active = item.status == status;
            crate::components::outline_status_segment(chips::base_status_label(status), active, status == WorkItemStatus::Completed, &theme)
                .on_click(cx.listener(move |this, _, _, cx| this.set_status(status, cx)))
        });
        let attention = (item.effective_status == WorkItemEffectiveStatus::UserActionRequired
            || item.rollup.unresolved_user_action_count > 0)
            .then(|| {
                let (glyph, label, color) =
                    chips::status_style(WorkItemEffectiveStatus::UserActionRequired, &theme);
                let count = item.rollup.unresolved_user_action_count;
                crate::components::outline_details_attention(glyph, label, color, count, &theme)
            });
        let branch_review = self.shell.upgrade().and_then(|shell| {
            let shell = shell.read(cx);
            item.chat_ids.iter().find_map(|chat_id| {
                let target = shell.branch_review_target(chat_id)?;
                let exists = shell.existing_branch_review(chat_id, target, cx).is_some();
                Some((chat_id.clone(), exists))
            })
        });
        let status_row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .children(crate::components::outline_status_readout(chips::base_status_label(item.status), &theme))
            .child(crate::components::outline_status_group(&theme).children(status_pills))
            .when_some(attention, |el, attention| el.child(attention))
            .when_some(self.pinned_plan_id(&item.id, cx), |el, plan_id| {
                el.child(
                    crate::work_outline::hints::details_button("work-item-open-plan", "Open plan", &theme)
                        .debug_selector(|| "work-item-open-plan".into())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_artifact(plan_id.clone(), window, cx)
                        })),
                )
            })
            .when(item.is_project, |el| el.child(
                crate::work_outline::hints::details_button("project-document-inventory", if self.documentation_inventory_loading { "Checking documents…" } else { "View documentation inventory" }, &theme)
                    .debug_selector(|| "project-document-inventory".into())
                    .on_click(cx.listener(|this, _, _, cx| this.scan_documentation(cx)))
            ))
            .when(item.is_project, |el| el.child(
                crate::work_outline::hints::details_button("project-resync-start", if self.resync_busy || self.resync_status_of() == "checking" { "Checking documents…" } else if matches!(self.resync_status_of(), "readyForReview" | "applying") { "View re-sync" } else { "Re-sync documentation" }, &theme)
                    .debug_selector(|| "project-resync-start".into())
                    .on_click(cx.listener(|this, _, _, cx| this.start_resync(cx)))
            ))
            .child(div().flex_1())
            .when_some(branch_review, |el, (chat_id, exists)| {
                el.child(crate::work_outline::hints::details_button("work-item-review-work", if exists { "Open review" } else { "Review this work" }, &theme)
                    .debug_selector(|| "work-item-review-work".into())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.shell.update(cx, |shell, cx| shell.open_branch_review_for_chat(chat_id.clone(), cx)).ok();
                    })))
            })
            .when(item.archived_at.is_none(), |el| {
                let space_id = self.space_id.clone();
                let item_id = item.id.clone();
                el.child(
                    crate::work_outline::hints::details_button("work-item-start-chat", "Start Chat", &theme)
                        .debug_selector(|| "work-item-start-chat".into())
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::StartChat {
                                space_id: space_id.clone(),
                                item_id: item_id.clone(),
                            })
                        })),
                )
            });

        // Description (collapsed until opened).
        let description_open = self.description_open || self.editing_description;
        let mut description = crate::components::outline_detail_section(&theme).child(
            crate::components::outline_section_header(
                "work-item-description-toggle",
                "Description".into(),
                description_open,
                &theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.description_open = !this.description_open;
                cx.notify();
            })),
        );
        if description_open {
            if self.editing_description {
                description = description
                    .child(
                        crate::components::outline_input_frame(&self.description_input, &theme)
                            .debug_selector(|| "work-item-description-editor".into()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                crate::work_outline::hints::details_button("work-item-description-save", "Save", &theme)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.save_description(cx)),
                                    ),
                            )
                            .child(
                                crate::work_outline::hints::details_button(
                                    "work-item-description-cancel",
                                    "Cancel",
                                    &theme,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.editing_description = false;
                                        cx.notify();
                                    },
                                )),
                            ),
                    );
            } else {
                let text = item.description.clone().filter(|d| !d.trim().is_empty());
                description = description.child(
                    crate::components::outline_description(text.clone().unwrap_or_else(|| "No description".into()), text.is_some(), &theme)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.begin_description_edit(window, cx)
                        })),
                );
            }
        }

        let description = description.children(self.linear_sync_marker(
            &item,
            &snapshot,
            mast_proto::linear::SYNC_FIELD_DESCRIPTION,
            &theme,
        ));
        let title_synced = self.linear_sync_marker(
            &item,
            &snapshot,
            mast_proto::linear::SYNC_FIELD_TITLE,
            &theme,
        );
        let linear = self.render_linear_section(&item, &snapshot, &theme, cx);
        let pull_request = self.render_pr_section(&item, &snapshot, &theme, cx);
        let artifacts = self.render_artifacts_section(&item, &snapshot, &theme, cx);
        let linear_hint = self.render_linear_paste_hint(&theme, cx);

        // Associated chats.
        let chat_rows = item.chat_ids.iter().enumerate().map(|(ix, chat_id)| {
            let chat = self.chats.iter().find(|chat| &chat.id == chat_id);
            let label =
                chat.map_or_else(|| format!("Missing chat · {chat_id}"), |c| c.title.clone());
            let indicator = chat.map(|c| {
                let status = crate::status_style::Status::from(c.status);
                crate::components::outline_chat_indicator(status, format!("work-item-chat-status-{ix}"), crate::status_style::status_style(status, theme.appearance).color, &theme, cx.entity_id(), cx)
            });
            let open_id = chat_id.clone();
            let remove_id = chat_id.clone();
            let missing = chat.is_none();
            crate::components::outline_details_list_row(("work-item-chat", ix), 24.0, &theme)
                .debug_selector(move || format!("work-item-chat-{ix}"))
                .when_some(indicator, |el, indicator| el.child(indicator))
                .child(
                    crate::components::outline_details_chat_label(ix, label, missing, &theme)
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if !missing {
                                cx.emit(DetailsEvent::OpenChat(open_id.clone()));
                            }
                        })),
                )
                .child(
                    crate::work_outline::hints::details_button(("work-item-chat-remove", ix), "Disassociate", &theme)
                        .debug_selector(move || format!("work-item-chat-remove-{ix}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.disassociate(remove_id.clone(), cx)
                        })),
                )
        }).collect::<Vec<_>>();
        let associated: HashSet<&str> = snapshot
            .items
            .iter()
            .flat_map(|item| item.chat_ids.iter().map(String::as_str))
            .collect();
        let candidates: Vec<(String, String)> = if self.associate_open {
            self.chats
                .iter()
                .filter(|chat| {
                    chat.visible
                        && chat.space_id.as_deref() == Some(self.space_id.as_str())
                        && !associated.contains(chat.id.as_str())
                })
                .map(|chat| (chat.id.clone(), chat.title.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let associate_list = self.associate_open.then(|| {
            div()
                .debug_selector(|| "work-item-associate-list".into())
                .flex()
                .flex_col()
                .pl(px(8.0))
                .when(candidates.is_empty(), |el| {
                    el.child(
                        crate::components::outline_detail_text("No unassociated chats in this Space".into(), 11.0, theme.text_faint, &theme),
                    )
                })
                .children(candidates.into_iter().enumerate().map(|(ix, (id, title))| {
                    crate::components::outline_associate_chat(ix, title, &theme)
                        .on_click(cx.listener(move |this, _, _, cx| this.associate(id.clone(), cx)))
                }))
        });
        let chats_section = crate::components::outline_details_list(&theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        crate::components::outline_list_heading(format!("Chats ({})", item.chat_ids.len()), &theme),
                    )
                    .child(
                        crate::work_outline::hints::details_button("work-item-associate-toggle", "Associate…", &theme)
                            .debug_selector(|| "work-item-associate-toggle".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.associate_open = !this.associate_open;
                                cx.notify();
                            })),
                    ),
            )
            .children(chat_rows)
            .when_some(associate_list, |el, list| el.child(list));

        // Immediate children.
        let children: Vec<WorkItemView> = item
            .child_ids
            .iter()
            .filter_map(|id| snapshot.item(id).cloned())
            .filter(|child| child.archived_at.is_none())
            .collect();
        let children_section = (!children.is_empty()).then(|| {
            crate::components::outline_details_list(&theme)
                .child(crate::components::outline_list_heading(format!("Items ({})", children.len()), &theme))
                .children(children.into_iter().enumerate().map(|(ix, child)| {
                    let (glyph, _, color) = chips::status_style(child.effective_status, &theme);
                    let space_id = self.space_id.clone();
                    let item_id = child.id.clone();
                    crate::components::outline_details_list_row(("work-item-child", ix), 22.0, &theme)
                        .cursor_pointer()
                        .child(div().w(px(12.0)).text_color(color).child(crate::components::outline_item_indicator(glyph, color, &theme)))
                        .child(crate::components::outline_child_title(child.title, &theme))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DetailsEvent::OpenItem {
                                space_id: space_id.clone(),
                                item_id: item_id.clone(),
                            })
                        }))
                }))
        });

        // External references (collapsed until opened).
        let references: Vec<_> = snapshot
            .external_references
            .iter()
            .filter(|reference| reference.work_item_id == item.id)
            .cloned()
            .collect();
        let refs_open = self.references_open || self.adding_reference;
        let mut refs_section = crate::components::outline_details_list(&theme).child(
            crate::components::outline_section_header(
                "work-item-references-toggle",
                format!("External references ({})", references.len()),
                refs_open,
                &theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.references_open = !this.references_open;
                cx.notify();
            })),
        );
        if refs_open {
            refs_section =
                refs_section.children(references.into_iter().enumerate().map(|(ix, reference)| {
                    let label = reference
                        .cached_title
                        .clone()
                        .unwrap_or_else(|| reference.external_id.clone());
                    let tip: SharedString =
                        format!("{} · {}", reference.provider, reference.url).into();
                    let url = reference.url.clone();
                    let id = reference.id.clone();
                    crate::components::outline_reference_row(&theme)
                        .child(
                            crate::icons::icon(crate::icons::GLOBAL)
                                .size(px(10.0))
                                .text_color(theme.text_faint),
                        )
                        .child(
                            crate::components::outline_reference_link(ix, label, &theme)
                                .tooltip(move |_, cx| cx.new(|_| TextTooltip(tip.clone())).into())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_reference(url.clone(), window, cx)
                                })),
                        )
                        .child(
                            crate::work_outline::hints::details_button(
                                ("work-item-reference-remove", ix),
                                "Remove",
                                &theme,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.remove_reference(id.clone(), cx),
                            )),
                        )
                }));
            if self.adding_reference {
                refs_section = refs_section
                    .child(
                        div()
                            .on_key_down(cx.listener(
                                |this, event: &gpui::KeyDownEvent, window, cx| {
                                    if event.keystroke.key == "enter" {
                                        this.add_reference(cx);
                                        cx.stop_propagation();
                                        window.prevent_default();
                                    }
                                },
                            ))
                            .child(crate::components::outline_input_frame(&self.reference_input, &theme)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                crate::work_outline::hints::details_button("work-item-reference-save", "Add", &theme)
                                    .on_click(cx.listener(|this, _, _, cx| this.add_reference(cx))),
                            )
                            .child(
                                crate::work_outline::hints::details_button("work-item-reference-cancel", "Cancel", &theme)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.adding_reference = false;
                                        cx.notify();
                                    })),
                            ),
                    );
            } else {
                refs_section = refs_section.child(
                    div().child(
                        crate::work_outline::hints::details_button("work-item-reference-add", "Add reference", &theme)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.adding_reference = true;
                                this.reference_input
                                    .update(cx, |input, cx| input.set_text("", cx));
                                let handle = this.reference_input.read(cx).focus_handle(cx);
                                window.focus(&handle, cx);
                                cx.notify();
                            })),
                    ),
                );
            }
        }

        // Project (templates): the project flag and its worker destination.
        let project_section = self.render_project_section(&item, &snapshot, &theme, cx);
        let swarm_section = self.render_swarm_section(&snapshot, &theme, cx);
        let queue_section = self.render_queue_section(&item, &snapshot, &theme, cx);
        let resync_section = if item.is_project { self.render_resync(&theme, cx) } else { None };

        // Container templates: rules, follow state and Apply.
        let container_template_section =
            self.render_container_template_section(&item, &snapshot, &theme, cx);

        // Archive / restore.
        let footer = if item.archived_at.is_some() {
            crate::components::outline_details_footer(true, &theme).child(
                crate::work_outline::hints::details_button("work-item-restore", "Restore", &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.restore(cx))),
            )
        } else {
            crate::components::outline_details_footer(false, &theme).child(
                crate::work_outline::hints::details_button("work-item-archive", "Archive…", &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.request_archive(cx))),
            )
        };

        let created_by = self.render_created_by(&item, &theme, cx);
        let required_actions = self.render_required_actions_section(&snapshot, &theme, cx);
        let proposals = self.render_proposals_section(&snapshot, &theme, cx);
        let error = self.error.clone();
        shell_frame.child(header).child(
            crate::components::outline_details_body(&theme)
                .child(title)
                .children(title_synced)
                .when_some(created_by, |el, line| el.child(line))
                .child(status_row)
                .children(price_chip.map(|chip| div().flex().child(chip)))
                .when_some(self.documentation_inventory.as_ref(), |el, inventory| {
                    let artifacts = inventory.get("artifacts").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    let pending = inventory.get("pending").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    let claims = inventory.get("claims").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                    let task_id = inventory.get("taskId").and_then(|v| v.as_str()).map(str::to_owned);
                    let space_id = self.space_id.clone();
                    let observed_at = inventory.get("observedAt").and_then(|v| v.as_i64()).filter(|at| *at > 0).and_then(chrono::DateTime::from_timestamp_millis).map(|time| time.with_timezone(&chrono::Local).format("%b %-d, %Y at %H:%M").to_string()).unwrap_or_else(|| "Not yet checked".into());
                    el.child(div().child("Documentation inventory")
                        .child(SharedString::from(format!("Recorded: {observed_at}")))
                        .when_some(task_id, |el, task_id| el.child(crate::work_outline::hints::details_button("project-document-task", "Open inventory task", &theme)
                            .debug_selector(|| "project-document-task".into())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(DetailsEvent::OpenItem { space_id: space_id.clone(), item_id: task_id.clone() });
                            }))))
                        .children(artifacts.into_iter().filter_map(|a| a.get("title").and_then(|v| v.as_str()).map(|s| div().child(SharedString::from(s.to_owned())))))
                        .children(pending.into_iter().filter_map(|p| p.as_str().map(|s| div().child(SharedString::from(format!("Pending: {s}")))))))
                        .when(claims.len() > 1, |el| el.children(claims.into_iter().map(|claim| {
                            let owner = claim["ownerDeviceId"].as_str().unwrap_or("Unknown owner");
                            let when = claim["observedAt"].as_i64().filter(|at| *at > 0).and_then(chrono::DateTime::from_timestamp_millis).map(|time| time.with_timezone(&chrono::Local).format("%b %-d, %Y at %H:%M").to_string()).unwrap_or_else(|| "Not yet checked".into());
                            let titles = claim["artifacts"].as_array().into_iter().flatten().filter_map(|a| a["title"].as_str()).collect::<Vec<_>>().join(", ");
                            let gaps = claim["pending"].as_array().into_iter().flatten().filter_map(|p| p.as_str()).collect::<Vec<_>>().join("; ");
                            div().child(SharedString::from(format!("Owner {owner} · {when}"))).child(SharedString::from(format!("Documents: {titles}"))).child(SharedString::from(format!("Pending: {gaps}")))
                        })))
                })
                .children(resync_section)
                .child(crate::components::outline_waiting_section(&theme)
                    .when_some(item.waiting_until, |el, until| {
                        let date = chrono::DateTime::from_timestamp_millis(until)
                            .map(|date| date.with_timezone(&chrono::Local).format("%b %-d, %Y").to_string()).unwrap_or_default();
                        let reason = item.waiting_reason.as_deref().filter(|reason| !reason.is_empty())
                            .map(|reason| format!(" · {reason}")).unwrap_or_default();
                        el.child(div().text_color(theme.text_muted).child(SharedString::from(format!("{date}{reason}"))))
                    })
                    .child(crate::components::outline_action_row(&theme)
                        .child(crate::work_outline::hints::details_button("waiting-tomorrow", "Tomorrow", &theme).debug_selector(|| "waiting-tomorrow".into()).on_click(cx.listener(|this, _, _, cx| this.set_waiting_until(Some(chrono::Utc::now().timestamp_millis() + 86_400_000), cx))))
                        .child(crate::work_outline::hints::details_button("waiting-week", "1 week", &theme).on_click(cx.listener(|this, _, _, cx| this.set_waiting_until(Some(chrono::Utc::now().timestamp_millis() + 604_800_000), cx))))
                        .child(crate::work_outline::hints::details_button("waiting-clear", "Clear", &theme).on_click(cx.listener(|this, _, _, cx| this.set_waiting_until(None, cx))))
                    )
                    .child(crate::components::outline_action_row(&theme).child(crate::components::outline_date_input_frame(&self.waiting_input, &theme, gpui::Focusable::focus_handle(self.waiting_input.read(cx), cx).is_focused(window)))
                        .child(crate::work_outline::hints::details_button("waiting-custom", "Set date", &theme).on_click(cx.listener(|this, _, _, cx| this.save_waiting_date(cx)))))
                )
                .child(required_actions)
                .when_some(swarm_section, |el, section| el.child(section))
                .children(linear)
                .children(pull_request)
                .child(artifacts)
                .child(description)
                .child(self.render_instructions_section(Some(&item), &snapshot, &theme, cx))
                .when_some(proposals, |el, section| el.child(section))
                .child(self.render_effective_section(&item, &snapshot, &theme, cx))
                .child(self.render_execution_section(&snapshot, &theme, cx))
                .child(chats_section)
                .when_some(children_section, |el, section| el.child(section))
                .child(refs_section)
                .child(project_section)
                .when_some(queue_section, |el, section| el.child(section))
                .child(container_template_section)
                .children(linear_hint)
                .when_some(error, |el, error| {
                    el.child(
                        crate::components::outline_detail_text(error, 11.0, theme.warning, &theme)
                            .debug_selector(|| "work-item-details-error".into()),
                    )
                })
                .child(footer),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_parse_github_linear_and_plain_links() {
        let pr = parse_reference(" https://github.com/acme/launch/pull/42/files ").unwrap();
        assert_eq!(
            (
                pr.provider.as_str(),
                pr.reference_type.as_str(),
                pr.external_id.as_str()
            ),
            ("github", "pullRequest", "acme/launch#42")
        );
        let issue = parse_reference("https://github.com/acme/launch/issues/7").unwrap();
        assert_eq!(issue.reference_type, "issue");
        let linear = parse_reference("https://linear.app/acme/issue/eng-12/fix-it").unwrap();
        assert_eq!(
            (linear.provider.as_str(), linear.external_id.as_str()),
            ("linear", "ENG-12")
        );
        let web = parse_reference("https://example.com/doc").unwrap();
        assert_eq!(
            (web.provider.as_str(), web.reference_type.as_str()),
            ("web", "link")
        );
        assert!(parse_reference("not a url").is_none());
        assert!(parse_reference("https://").is_none());
    }
}

#[cfg(test)]
mod manager_settings_tests {
    use super::*;
    use mast_proto::{StandingRole, StandingRoleKind, StandingRoleModel, StandingRoleState};

    fn role(chain: &[&str], current: Option<&str>) -> StandingRole {
        StandingRole {
            id: "r".into(),
            role: StandingRoleKind::Manager,
            scope_item_id: "p".into(),
            current_chat_id: current.map(str::to_owned),
            chain: chain.iter().map(|c| (*c).to_owned()).collect(),
            fallback_chain: Vec::new(),
            state: StandingRoleState::Idle,
            worker_model: None,
            read_only: None,
        }
    }

    #[test]
    fn the_hand_off_log_is_newest_first_marks_the_current_chat_and_caps_at_six() {
        assert!(hand_off_log_lines(None, |_| None).is_empty());
        assert!(hand_off_log_lines(Some(&role(&[], None)), |_| None).is_empty());
        let titles = |id: &str| (id != "c1").then(|| format!("Chat {id}"));
        let lines = hand_off_log_lines(Some(&role(&["c1", "c2", "c3"], Some("c3"))), titles);
        assert_eq!(lines, ["3. Chat c3 (current)", "2. Chat c2", "1. Earlier Manager chat"]);
        let many: Vec<String> = (1..=9).map(|n| format!("c{n}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let lines = hand_off_log_lines(Some(&role(&refs, Some("c9"))), titles);
        assert_eq!((lines.len(), lines[0].as_str(), lines[5].as_str()), (6, "9. Chat c9 (current)", "4. Chat c4"));
    }

    fn entry(harness: &str, model: Option<&str>) -> StandingRoleModel {
        StandingRoleModel { harness: harness.into(), model: model.map(str::to_owned) }
    }

    #[test]
    fn fallback_chain_edits_add_remove_and_reorder() {
        let chain = vec![entry("codex", None), entry("claude-code", Some("claude-opus-5-5"))];
        assert_eq!(
            edit_fallback_chain(&chain, &ChainEdit::Toggle(entry("cursor", None))).unwrap().last(),
            Some(&entry("cursor", None))
        );
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Remove(0)).unwrap(), vec![entry("claude-code", Some("claude-opus-5-5"))]);
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Up(1)).unwrap()[0], entry("claude-code", Some("claude-opus-5-5")));
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Down(0)).unwrap()[1], entry("codex", None));
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Remove(0)).and_then(|c| edit_fallback_chain(&c, &ChainEdit::Remove(0))).unwrap(), vec![],
            "removing the last entry sends an empty chain, which turns the fallback off");
    }

    #[test]
    fn a_chip_click_toggles_its_entry_in_the_chain() {
        let sonnet = entry("claude-code", Some("claude-sonnet-5-5"));
        let opus = entry("claude-code", Some("claude-opus-5-5"));
        let chain = vec![sonnet.clone(), opus.clone()];
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Toggle(sonnet.clone())).unwrap(), vec![opus.clone()],
            "a chip already in the chain removes it");
        let off = edit_fallback_chain(&[opus.clone()], &ChainEdit::Toggle(opus.clone())).unwrap();
        assert!(off.is_empty(), "toggling the last entry off sends an empty chain: the fallback is off");
        assert_eq!(edit_fallback_chain(&off, &ChainEdit::Toggle(opus.clone())).unwrap(), vec![opus.clone()], "and on again");
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Toggle(entry("codex", None))).unwrap().last(), Some(&entry("codex", None)));
        let full: Vec<_> = (0..mast_proto::MAX_FALLBACK_CHAIN).map(|ix| entry(&format!("h{ix}"), None)).collect();
        assert_eq!(edit_fallback_chain(&full, &ChainEdit::Toggle(entry("codex", None))), None, "a full chain takes no more");
        assert!(edit_fallback_chain(&full, &ChainEdit::Toggle(full[0].clone())).is_some(), "but a full chain still drops one");
    }

    #[test]
    fn fallback_chain_edits_that_change_nothing_send_nothing() {
        let chain = vec![entry("codex", None), entry("cursor", None)];
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Up(0)), None);
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Down(1)), None);
        assert_eq!(edit_fallback_chain(&chain, &ChainEdit::Remove(2)), None);
    }

    #[test]
    fn fallback_chain_lines_number_each_entry() {
        let chain = vec![entry("codex", None), entry("claude-code", Some("claude-opus-5-5"))];
        assert_eq!(fallback_chain_lines(&chain), ["1. codex", "2. claude-code, claude-opus-5-5"]);
    }
}

#[cfg(test)]
mod resync_diff_tests {
    use super::fold_resync_diff;
    use serde_json::json;

    fn line(kind: &str, text: &str) -> serde_json::Value {
        json!({"kind": kind, "text": text})
    }

    #[test]
    fn a_change_near_the_end_of_a_long_plan_is_shown_with_context() {
        let mut diff: Vec<_> = (0..1000).map(|n| line("same", &format!("line {n}"))).collect();
        diff.push(line("removed", "old end"));
        diff.push(line("added", "new end"));
        let (shown, hidden) = fold_resync_diff(&diff);
        assert_eq!(hidden, 0);
        assert!(shown.iter().any(|(mark, text)| *mark == "+ " && text == "new end"));
        assert!(shown.iter().any(|(mark, text)| *mark == "- " && text == "old end"));
        assert!(shown.len() < 20, "unchanged runs fold away: {}", shown.len());
    }

    #[test]
    fn separators_count_against_the_cap() {
        // 200 single-line changes, each far from the next, so every kept
        // group is followed by a folding separator.
        let mut diff = Vec::new();
        for n in 0..200 {
            diff.push(line("added", &format!("new {n}")));
            diff.extend((0..20).map(|k| line("same", &format!("same {n}-{k}"))));
        }
        let (shown, hidden) = fold_resync_diff(&diff);
        assert!(shown.len() <= 600, "shown {}", shown.len());
        assert!(hidden > 0);
        // Seven lines are kept around each change, so most are cut.
        assert!(hidden > 700, "hidden {hidden}");
    }

    #[test]
    fn more_changed_lines_than_the_cap_are_counted_as_hidden() {
        let diff: Vec<_> = (0..700).map(|n| line("added", &format!("new {n}"))).collect();
        let (shown, hidden) = fold_resync_diff(&diff);
        assert_eq!(shown.len(), 600);
        assert_eq!(hidden, 100);
    }
}
