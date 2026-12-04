//! The directive block of the hand-off dialog: what changed in the project's
//! directives since the last approved hand-off, with an "Accept all" checkbox
//! (checked by default). Confirm reviews first, then hands off, and the
//! hand-off always proceeds: a review that failed only changes the completion
//! notice ("N directive changes still need review").
//!
//! The block reads the shared directives store of the chat's project. It is
//! absent when the project has no directive change, and a muted line says so
//! when the changes could not be loaded. A chat with no project, or a host
//! that cannot serve the ledger, has no block and the dialog is exactly what
//! it was.
use super::*;
use super::work_outline_ui::WorkOutlineModal;

use mast_proto::directives::ReviewDirectivesParams;
use mast_proto::{HandOffOrchestratorParams, WorkOutlineError};

use crate::state::AppState;
use crate::work_outline::actions::WorkOutlineActions;
use crate::work_outline::directive_rows::{self as rows, DiffChips, DiffRow, Group, RowMeta};
use crate::work_outline::directives_model as model;
use crate::work_outline::directives_store::{
    DirectivesStore, Load, SurfaceLease, decode_reply, store_for, with_target,
};

/// Rows the block lists before "N more".
pub(super) const SHOWN_ROWS: usize = 5;

/// Where the chat's directives live.
pub(super) struct Target {
    pub space_id: String,
    pub project: String,
    /// The device that runs the hand-off, when it is not this one.
    pub host_device: Option<String>,
}

/// The chat's project (the nearest one at or above its work item) and the
/// device that will run the hand-off.
pub(super) fn target_for(state: &AppState, chat_id: &str) -> Option<Target> {
    let chat = state.chats.iter().find(|chat| chat.id == chat_id)?;
    let space_id = chat.space_id.clone()?;
    let load = state.work_outline(&space_id);
    let snapshot = load.snapshot()?;
    let item_id = crate::work_outline::instructions::assigned_chats(snapshot).remove(chat_id)?;
    let project = crate::work_outline::model::item_path(snapshot, &item_id)
        .into_iter()
        .rev()
        .find(|item| item.is_project)
        .map(|item| item.id.clone())?;
    let host_device = (!state.is_local_device(&chat.device_id)).then(|| chat.device_id.clone());
    Some(Target {
        space_id,
        project,
        host_device,
    })
}

/// The dialog's directive state: the shared store, this dialog's lease on it
/// (closing the dialog drops it), and the checkbox.
pub(super) struct DialogDirectives {
    pub(super) state: Entity<AppState>,
    pub(super) space_id: String,
    pub(super) project: String,
    pub(super) host_device: Option<String>,
    pub(super) store: Entity<DirectivesStore>,
    pub(super) accept: bool,
    _lease: SurfaceLease,
    _observation: Subscription,
}

/// What the block shows.
pub(super) enum BlockState {
    /// No change, still loading, or a host that cannot serve the ledger.
    Hidden,
    /// The changes could not be loaded: a muted line, no checkbox.
    Failed,
    Ready(Block),
}

pub(super) struct Block {
    pub chips: DiffChips,
    pub rows: Vec<(DiffRow, Option<RowMeta>)>,
    pub more: usize,
}

pub(super) fn block_state(directives: &DialogDirectives, cx: &App) -> BlockState {
    let store = directives.store.read(cx);
    let floor = model::lapse_floor(store.approved_base(), store.now_ms());
    match store.load() {
        Load::Failed(_) => BlockState::Failed,
        Load::Ready => match store.diff() {
            Some(diff) if diff.is_empty() => BlockState::Hidden,
            Some(diff) => {
                let state = directives.state.read(cx);
                let chat_title = |id: &str| {
                    state
                        .chats
                        .iter()
                        .find(|chat| chat.id == id)
                        .and_then(|chat| chat.title.clone())
                };
                let listed: Vec<DiffRow> = rows::diff_rows(diff, store.views(), floor)
                    .into_iter()
                    .filter(|row| matches!(row.group, Group::New | Group::Changed))
                    .collect();
                let more = listed.len().saturating_sub(SHOWN_ROWS);
                let now_ms = store.now_ms();
                BlockState::Ready(Block {
                    chips: rows::diff_chips(diff, store.approved_base(), store.latest_revision()),
                    rows: listed
                        .into_iter()
                        .take(SHOWN_ROWS)
                        .map(|row| {
                            let meta = row.view.as_ref().map(|view| rows::row_meta(view, now_ms, &chat_title));
                            (row, meta)
                        })
                        .collect(),
                    more,
                })
            }
            None => BlockState::Failed,
        },
        _ => BlockState::Hidden,
    }
}

/// The most the change rows take before they scroll, so the summary field stays near the top of
/// the dialog body however long the diff is.
pub(super) const ROWS_MAX_HEIGHT: f32 = 200.0;

/// The block inserted above the summary field, or `None` when the dialog has
/// no directive state or nothing to show.
pub(super) fn block(
    directives: Option<&DialogDirectives>,
    submitting: bool,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> Option<AnyElement> {
    let directives = directives?;
    match block_state(directives, cx) {
        BlockState::Hidden => None,
        BlockState::Failed => Some(
            div()
                .mb(px(10.0))
                .debug_selector(|| "hand-off-directive-error".into())
                .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                .text_color(theme.text_muted)
                .child("Couldn't load directive changes")
                .into_any_element(),
        ),
        BlockState::Ready(block) => {
            let (space_id, project) = (directives.space_id.clone(), directives.project.clone());
            let mut listed = div().flex().flex_col().gap(px(4.0));
            for (row, meta) in &block.rows {
                let row_base = format!("hand-off-directive-row-{}", row.label);
                let body = match meta {
                    Some(meta) => rows::row_body(row, meta, &row_base, theme),
                    None => div().flex_1().min_w_0().child(rows::text(row.text.clone(), 12.0, theme.text)),
                };
                listed = listed.child(
                    div()
                        .debug_selector(move || row_base)
                        .min_w_0()
                        .flex()
                        .items_start()
                        .gap(px(6.0))
                        .child(
                            rows::text(row.label.clone(), 10.5, theme.text_muted)
                                .font_family(theme.font_mono.clone())
                                .flex_none()
                                .w(px(40.0)),
                        )
                        .child(body),
                );
            }
            use crate::components::dialog_parts as parts;
            let checkbox = parts::dialog_check(
                theme,
                "hand-off-directive-accept",
                directives.accept,
                parts::label_for(theme, "Accept all waiting rows before handing off", "Accept all waiting rows"),
            )
            .debug_selector(|| "hand-off-directive-accept".into())
            .mb(px(10.0))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_hand_off_directive_accept(cx)));
            let open_diff = crate::components::button_disabled(
                "hand-off-directive-open-diff",
                "Open diff",
                crate::components::ButtonVariant::Ghost,
                crate::components::ButtonSize::Sm,
                theme,
                submitting,
            )
            .debug_selector(|| "hand-off-directive-open-diff".into())
            .when(!submitting, |el| {
                el.on_click(cx.listener(move |this, _, _, cx| {
                    this.open_directive_diff(space_id.clone(), project.clone(), cx)
                }))
            });
            // Compact keeps the counts and Open diff; the rows are Minimal and Guided only.
            let show_rows = parts::shows_optional(theme);
            Some(
                div()
                    .debug_selector(|| "hand-off-directive-diff".into())
                    .flex()
                    .flex_col()
                    .child(
                        parts::dialog_callout(theme).mb(px(10.0)).child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("Directive changes:"))
                                .child(rows::chips_row(&block.chips, "", theme))
                                .child(open_diff),
                        ),
                    )
                    .when(show_rows, |el| {
                        el.child(
                            div()
                                .id("hand-off-directive-rows")
                                .debug_selector(|| "hand-off-directive-rows".into())
                                .min_w_0()
                                .mb(px(6.0))
                                .max_h(px(ROWS_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .child(listed.debug_selector(|| "hand-off-directive-rows-content".into())),
                        )
                        .when(block.more > 0, |el| {
                            el.child(rows::text(format!("and {} more", block.more), 10.5, theme.text_faint).mb(px(6.0)))
                        })
                    })
                    .child(checkbox)
                    .into_any_element(),
            )
        }
    }
}

/// What Confirm sends before the hand-off: the pending rows the block showed.
pub(super) struct ReviewPlan {
    pub space_id: String,
    pub project: String,
    /// The device that runs the hand-off, so the review lands where the
    /// successor's prompt is rendered.
    pub target: Option<String>,
    pub ids: Vec<String>,
    pub store: Entity<DirectivesStore>,
}

/// The review Confirm runs first, when the checkbox is on and the block is
/// showing a change. `ids` can be empty (rows already accepted elsewhere): the
/// base is still recorded.
pub(super) fn plan(directives: Option<&DialogDirectives>, cx: &App) -> Option<ReviewPlan> {
    let directives = directives.filter(|directives| directives.accept)?;
    let store = directives.store.read(cx);
    let diff = store.diff().filter(|diff| !diff.is_empty())?;
    if !matches!(store.load(), Load::Ready) {
        return None;
    }
    let shown = rows::diff_rows(diff, store.views(), model::lapse_floor(store.approved_base(), store.now_ms()));
    Some(ReviewPlan {
        space_id: directives.space_id.clone(),
        project: directives.project.clone(),
        target: directives.host_device.clone(),
        ids: rows::shown_pending(&shown, Some(&directives.project), false),
        store: directives.store.clone(),
    })
}

/// Approve exactly `plan.ids`, 64 to a call, each chunk idempotent. Returns
/// how many of them are still unapproved: a group that fails applies nothing
/// and the groups after it are never sent, but the groups before it landed.
async fn run_review(actions: &WorkOutlineActions, plan: &ReviewPlan) -> usize {
    let mut approved = 0;
    for chunk in model::accept_chunks(&plan.ids) {
        let count = chunk.decisions.len();
        let params = ReviewDirectivesParams {
            space_id: plan.space_id.clone(),
            project_item_id: Some(plan.project.clone()),
            review_id: None,
            decisions: chunk.decisions,
            accept_all: None,
            operation_id: chunk.operation_id,
        };
        let reply = actions
            .call(
                mast_rpc::methods::REVIEW_DIRECTIVES,
                with_target(&params, plan.target.as_deref()),
                decode_reply,
            )
            .await;
        if reply.is_err() {
            break;
        }
        approved += count;
    }
    plan.ids.len() - approved
}

type HandOffReply = Result<mast_proto::CreateChatForWorkItemReply, WorkOutlineError>;

/// How Confirm hands off: straight away (no review), or after the review.
pub(super) enum Step {
    Direct(Task<HandOffReply>),
    AfterReview(Box<(ReviewPlan, HandOffOrchestratorParams, WorkOutlineActions)>),
}

impl Step {
    /// The hand-off's reply and how many directive changes the review could not
    /// accept. The hand-off runs whatever the review said.
    pub(super) async fn run(self, this: &gpui::WeakEntity<Shell>, cx: &mut gpui::AsyncApp) -> (HandOffReply, usize) {
        match self {
            Self::Direct(task) => (task.await, 0),
            Self::AfterReview(review) => {
                let (plan, params, actions) = *review;
                let unreviewed = run_review(&actions, &plan).await;
                if unreviewed == 0 {
                    this.update(cx, |_, cx| plan.store.update(cx, |store, cx| store.record_base(cx))).ok();
                }
                (actions.hand_off_orchestrator(params).await, unreviewed)
            }
        }
    }
}

/// `N directive changes still need review`, for the completion notice.
pub(super) fn unreviewed_text(count: usize) -> String {
    if count == 1 {
        "1 directive change still needs review".to_owned()
    } else {
        format!("{count} directive changes still need review")
    }
}

impl Shell {
    /// Start the dialog's directive state once the chat's project is known
    /// (the open dialog, or the outline arriving after it). Safe to call again.
    pub(super) fn start_hand_off_directives(&mut self, cx: &mut Context<Self>) {
        let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_ref() else { return };
        if dialog.directives.is_some() {
            return;
        }
        let chat_id = dialog.chat_id.clone();
        let Some(target) = target_for(self.state.read(cx), &chat_id) else { return };
        let store = store_for(&self.state, &target.space_id, Some(target.project.as_str()), cx);
        let observed = chat_id.clone();
        let observation = cx.observe(&store, move |this: &mut Shell, _, cx| {
            this.hand_off_directives_changed(&observed, cx)
        });
        let lease = store.update(cx, |store, cx| store.open_surface(true, cx));
        let directives = DialogDirectives {
            state: self.state.clone(),
            space_id: target.space_id,
            project: target.project,
            host_device: target.host_device,
            store,
            accept: true,
            _lease: lease,
            _observation: observation,
        };
        if let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_mut()
            && dialog.chat_id == chat_id
        {
            dialog.directives = Some(directives);
            cx.notify();
        }
    }

    fn hand_off_directives_changed(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        if matches!(self.work_outline_modal.as_ref(), Some(WorkOutlineModal::HandOff(dialog)) if dialog.chat_id == chat_id) {
            cx.notify();
        }
    }

    pub(super) fn toggle_hand_off_directive_accept(&mut self, cx: &mut Context<Self>) {
        if let Some(WorkOutlineModal::HandOff(dialog)) = self.work_outline_modal.as_mut()
            && !dialog.submitting
            && let Some(directives) = dialog.directives.as_mut()
        {
            directives.accept = !directives.accept;
            cx.notify();
        }
    }
}

#[cfg(test)]
#[path = "hand_off_directives_tests.rs"]
mod tests;
