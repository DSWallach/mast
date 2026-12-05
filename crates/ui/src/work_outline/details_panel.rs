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
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Subscription,
    WeakEntity, Window, div, prelude::*, px,
};
use mast_proto::{ArchiveWorkItemParams, RestoreWorkItemParams, UpdateWorkItemParams, WorkItemChanges};

use super::actions::{ActionTask, new_operation_id};
use super::command::{
    WorkOutlineArchiveRequest, WorkOutlineConfirmRequest, WorkOutlineParentChoice,
};
use super::model::{self, OutlineChat};
use super::store::{WorkItemStatus, WorkItemView, WorkOutlineSnapshot};
use crate::composer::skill_completion::{SkillCompletion, SkillInsertion, SkillSource};
use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::shell::Shell;
use crate::state::AppState;
use crate::theme::Theme;

#[path = "details_instructions.rs"]
mod instructions_section;
pub(crate) use instructions_section::InstructionDraft;

#[path = "details_context_profile.rs"]
mod context_profile_section;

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

#[path = "details_tab.rs"]
mod tab_section;

#[path = "details_space_manager.rs"]
mod space_manager_section;

#[path = "details_swarm.rs"]
mod swarm_section;
#[path = "details_living_docs.rs"]
mod living_docs_section;

#[path = "details_role_tree.rs"]
mod role_tree_section;
#[cfg(feature = "snapshot")]
pub(crate) use swarm_section::{preview_chats as swarm_preview_chats, preview_snapshot as swarm_preview_snapshot};

#[path = "details_models.rs"]
mod models_section;

#[path = "details_pricing.rs"]
mod pricing_section;

#[path = "details_sections.rs"]
mod sections_support;

#[path = "details_header.rs"]
mod header_section;

#[path = "details_chats.rs"]
mod chats_section;

#[path = "details_queue.rs"]
mod queue_section;

#[path = "details_waiting.rs"]
mod waiting_section;

#[path = "details_description.rs"]
mod description_section;

#[path = "details_references.rs"]
mod references_section;

#[path = "details_directives.rs"]
mod directives_section;

#[path = "details_documentation.rs"]
mod documentation_section;

#[path = "details_project.rs"]
mod project_section;

#[path = "details_resync.rs"]
mod resync_section;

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
    /// "Set Lead… / Set Coordinator…" on this item (the shell opens the dialog).
    SetRole {
        space_id: String,
        item_id: String,
        choice: super::set_role::RoleChoice,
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
    /// "Open diff" on the Directives section: the project's hand-off contents.
    OpenDirectiveDiff {
        space_id: String,
        item_id: String,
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

pub(crate) struct WorkItemDetails {
    /// Paint the right-sidebar panel surface (like every other right tab) instead of the page surface.
    pub(crate) panel_surface: bool,
    state: Entity<AppState>,
    shell: WeakEntity<Shell>,
    /// Space settings → Roles → Space Manager: the card, made on first draw
    /// of the Space root and kept so a call in flight survives a redraw.
    pub(super) space_manager_card: Option<Entity<crate::settings::space_manager::SpaceManagerSettings>>,
    pub(crate) space_id: String,
    pub(crate) item_id: String,
    snapshot: Option<Arc<WorkOutlineSnapshot>>,
    chats: Arc<Vec<OutlineChat>>,
    focus: FocusHandle,
    title_input: Entity<ComposerInput>,
    editing_title: bool,
    /// Which sections are open, per item kind (`section_state`).
    sections: super::section_state::SectionStore,
    /// One focus handle per section header, so Tab reaches it and Enter or
    /// Space toggles it.
    section_focus: std::collections::HashMap<&'static str, FocusHandle>,
    /// Sections that were forced open on the last render.
    forced_sections: HashSet<&'static str>,
    /// The page `forced_sections` was recorded for; a different page starts it over.
    forced_page: Option<(super::section_state::DetailKind, String)>,
    description_input: Entity<ComposerInput>,
    waiting_input: Entity<ComposerInput>,
    editing_description: bool,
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
    /// The one instruction being written or edited (explicit Save/Cancel).
    pub(crate) instruction_draft: Option<InstructionDraft>,
    /// The right-pane Details tab's copy: no close button or breadcrumb, the
    /// sections in the tab's order (`details_tab.rs`).
    embedded: bool,
    /// The chat the Item tab sits beside: the role tree marks it, and the
    /// Space Manager's tab reads its role from it.
    pub(crate) role_chat_id: Option<String>,
    /// The Item tab's pull requests (D-161): the item's own, then its chats'
    /// deliberate links, merged by the Shell (`item_tab_pull_requests`).
    pub(crate) item_prs: Vec<mast_proto::PullRequestRef>,
    /// The Details tab's sections that need attention this frame (beyond a
    /// renderer's own forcing rule); they open unless the user closed them.
    tab_attention: HashSet<&'static str>,
    /// The attention episode of each section in `tab_attention` this frame
    /// (Details C): a fold made during one episode does not hide the next.
    tab_episode: HashMap<&'static str, u64>,
    /// The draft text this surface last saw in the shared store.
    draft_seen: Option<String>,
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
    /// The Directives section (`details_directives.rs`).
    pub(crate) directives: directives_section::DirectivesDetailsState,
    /// The project's Manager section (`details_manager.rs`).
    manager: manager_section::ManagerState,
    /// The collapsed Swarm section of a project item (W5-T4).
    pub(crate) swarm: swarm_section::SwarmState,
    /// The Living docs ledger of a project item (R23, `details_living_docs.rs`).
    pub(crate) living_docs: living_docs_section::LivingDocsState,
    /// Per-role model defaults: the table, its editor and the Undo toast (`details_models.rs`).
    models: models_section::ModelsState,
    /// Cached model price status and the re-fetch control (`details_pricing.rs`).
    pricing: pricing_section::PricingState,
    /// Space context profiles: compiled role slices and `.mast/AGENTS.md` / `.mast/context.toml` editor.
    context_profile: context_profile_section::ContextProfileState,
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
        let context_agents_input = cx.new(|cx| {
            ComposerInput::new("Markdown sections tagged with <!-- mast: roles=... -->", cx)
                .with_text_metrics(12.0, 17.5)
                .with_auto_grow()
        });
        let context_toml_input = cx.new(|cx| {
            ComposerInput::new("[profile.default]\nbudget_tokens = 1200", cx)
                .with_text_metrics(12.0, 17.5)
                .with_auto_grow()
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
            cx.subscribe(&context_agents_input, |_, _, event, cx| {
                if matches!(event, ComposerInputEvent::Edited) {
                    cx.notify();
                }
            }),
            cx.subscribe(&context_toml_input, |_, _, event, cx| {
                if matches!(event, ComposerInputEvent::Edited) {
                    cx.notify();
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
            space_manager_card: None,
            space_id,
            item_id,
            snapshot: None,
            chats: Arc::default(),
            focus: cx.focus_handle(),
            title_input,
            editing_title: false,
            sections: super::section_state::SectionStore::default(),
            section_focus: std::collections::HashMap::new(),
            forced_sections: HashSet::new(),
            forced_page: None,
            description_input,
            waiting_input,
            editing_description: false,
            reference_input,
            adding_reference: false,
            associate_open: false,
            in_flight: HashSet::new(),
            error: None,
            instruction_draft: None,
            embedded: false,
            role_chat_id: None,
            item_prs: Vec::new(),
            tab_attention: HashSet::new(),
            tab_episode: HashMap::new(),
            draft_seen: None,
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
            execution_draft: None,
            execution_root_input,
            execution_ref_inputs: Vec::new(),
            execution_reset_op: Default::default(),
            execution_validation: Default::default(),
            execution_error: None,
            required_actions,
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
            directives: Default::default(),
            manager: Default::default(),
            swarm: Default::default(),
            living_docs: Default::default(),
            models: Default::default(),
            pricing: Default::default(),
            context_profile: context_profile_section::ContextProfileState::new(
                context_agents_input,
                context_toml_input,
            ),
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
            panel_surface: false,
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
    ) -> bool {
        let same_snapshot = match (&self.snapshot, &snapshot) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        let changed = !same_snapshot || *self.chats != *chats;
        if changed {
            self.snapshot = snapshot;
            self.chats = chats;
        }
        changed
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
            || self.context_profile_draft_dirty(cx)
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
            } else if self.context_profile_draft_dirty(cx) {
                "Your edits to the Space context profile files have not been saved.".into()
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
                        this.clear_shared_draft(cx);
                        cx.notify();
                    })
                    .is_ok();
                if discarded {
                    cx.defer(then);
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
        self.discard_context_profile_draft();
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

pub(super) use sections_support::{explained_group, one, section_group};

impl WorkItemDetails {
    /// Breadcrumbs (the Space root, then each ancestor as a link), the panel
    /// marks and Close.
    fn render_breadcrumb_header(
        &self,
        item: &WorkItemView,
        snapshot: &WorkOutlineSnapshot,
        close: gpui::Stateful<gpui::Div>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let path = model::item_path(snapshot, &item.id);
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
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(14.0))
            .pt(px(10.0))
            .child(crate::components::outline_breadcrumbs(theme).children(crumbs))
            .child(close)
    }

    /// The title, or its editor (Enter saves).
    fn render_title(&self, item: &WorkItemView, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.editing_title {
            div()
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "enter" {
                        this.save_title(cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }
                }))
                .child(crate::components::outline_input_frame(&self.title_input, theme))
                .into_any_element()
        } else {
            crate::components::outline_details_title(item.title.clone(), theme)
                .on_click(cx.listener(|this, _, window, cx| this.begin_title_edit(window, cx)))
                .into_any_element()
        }
    }
}

impl Render for WorkItemDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        self.sync_skill_sources(cx);
        self.sync_shared_draft(cx);
        let shell_frame = crate::components::outline_details_frame(&theme)
            .when(self.panel_surface, |el| el.bg(theme.panel_bg()))
            .track_focus(&self.focus)
            .children(crate::components::help_card("item-details", "Item details", "Use item details to manage instructions, references, and work status.", &theme, cx))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                if this.models_escape() {
                    window.focus(&this.focus, cx);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.instruction_draft.is_some() {
                    if this.instruction_draft_dirty(cx) {
                        this.confirm_discard(cx, |_| {});
                    } else {
                        this.cancel_instruction(cx);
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
                } else if this.directive_edit_open() {
                    this.cancel_directive_edit(cx);
                } else {
                    this.request_close(cx);
                }
                window.focus(&this.focus, cx);
                cx.stop_propagation();
                cx.notify();
            }));
        let close = crate::components::outline_details_close(&theme)
            .on_click(cx.listener(|this, _, _, cx| this.request_close(cx)));
        self.watch_directives_focus(window, cx);
        if self.is_space_root() {
            // The Space Manager's chat shows its Details tab on the Space root.
            if self.embedded {
                return self.render_space_manager_details(shell_frame, &theme, cx);
            }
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
        if self.embedded {
            return self.render_details_tab(shell_frame, &item, &snapshot, &theme, window, cx);
        }
        let header = self.render_breadcrumb_header(&item, &snapshot, close, &theme, cx);
        let title = self.render_title(&item, &theme, cx);
        let title_synced = self.linear_sync_marker(&item, &snapshot, mast_proto::linear::SYNC_FIELD_TITLE, &theme);
        let path_line = self.render_path_line(&item, &snapshot, &theme);
        let status_chips = self.render_header_chips(&item, &snapshot, &theme, cx);
        let rail = self.render_glance_rail(&item, &snapshot, &theme, cx);
        let action_bar = self.render_action_bar(&item, &snapshot, &theme, cx);
        let work = vec![
            self.render_required_actions_section(&snapshot, &theme, cx),
            self.render_chats_section(&item, &snapshot, &theme, cx),
            self.render_items_section(&item, &snapshot, &theme, cx),
            self.render_queue_section(&item, &snapshot, &theme, cx),
            self.render_swarm_section(&snapshot, &theme, cx),
            self.render_living_docs_section(&snapshot, &theme, cx),
            self.render_waiting_section(&item, &snapshot, &theme, cx),
        ];
        let models = vec![self.render_models_section(Some(&item), &snapshot, &theme, cx)];
        let context = vec![
            self.render_description_section(&item, &snapshot, &theme, cx),
            self.render_instructions_section(Some(&item), &snapshot, &theme, cx),
            self.render_directives_section(Some(&item), &snapshot, &theme, cx),
            self.render_proposals_section(&snapshot, &theme, cx),
            self.render_effective_section(&item, &snapshot, &theme, cx),
            self.render_artifacts_section(&item, &snapshot, &theme, cx),
            self.render_documentation_section(&item, &snapshot, &theme, cx),
            self.render_references_section(&item, &snapshot, &theme, cx),
            self.render_integrations_section(&item, &snapshot, &theme, cx),
        ];
        let project = vec![
            self.render_project_section(&item, &snapshot, &theme, cx),
            self.render_manager_section(&snapshot, &theme, cx),
            self.render_execution_section(&snapshot, &theme, cx),
            self.render_container_template_section(&item, &snapshot, &theme, cx),
            self.render_resync_section(&item, &snapshot, &theme, cx),
        ];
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
        let error = self.error.clone();
        let sections = [
            explained_group("details-group-work", "Work", &crate::guided_help::ITEM_WORK, work, &theme, cx),
            explained_group("details-group-models", "Models", &crate::guided_help::ITEM_LAUNCH_ROLES, models, &theme, cx),
            explained_group("details-group-context", "Context", &crate::guided_help::ITEM_CONTEXT, context, &theme, cx),
            explained_group("details-group-project", "Project", &crate::guided_help::ITEM_PROJECT, project, &theme, cx),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        let sections = match rail {
            Some(rail) => vec![crate::components::page_with_side_column(sections, rail, &theme).into_any_element()],
            None => sections,
        };
        shell_frame.child(header).child(
            crate::components::outline_details_body(&theme)
                .children(path_line)
                .child(title)
                .children(title_synced)
                .child(status_chips)
                .child(action_bar)
                .children(sections)
                .when_some(error, |el, error| {
                    el.child(
                        crate::components::outline_detail_text(error, 11.0, theme.warning, &theme)
                            .debug_selector(|| "work-item-details-error".into()),
                    )
                })
                .child(footer),
        )
        .when(self.panel_surface, |el| el.children(crate::components::learn_strip(&crate::guided_help::ITEM_PAGE, &theme, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_stays_under_the_line_budget() {
        let src = include_str!("details_panel.rs");
        let start = src.find("fn render(&mut self, window: &mut Window").expect("render is in this file");
        let body = &src[start..];
        let end = body.find("\n    }\n").expect("render ends");
        assert!(body[..end].lines().count() <= 150, "render() grew to {} lines", body[..end].lines().count());
        let non_test = src.split("#[cfg(test)]\nmod ").next().expect("a first part");
        assert!(non_test.lines().count() <= 1700, "details_panel.rs grew to {} lines", non_test.lines().count());
    }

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
            disabled_at_ms: None,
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
        let off = edit_fallback_chain(std::slice::from_ref(&opus), &ChainEdit::Toggle(opus.clone())).unwrap();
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
