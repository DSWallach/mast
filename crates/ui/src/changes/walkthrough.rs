//! Presentation and coverage of an ordered review over an existing diff.
use super::{Changes, DiffRow, FileDiff, review_state::hunk_identity};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::{cell::Cell, rc::Rc};

use gpui::{
    App, Context, Entity, FocusHandle, KeyBinding, Render, Subscription, Task, Window, actions,
    div, prelude::*, px,
};
use mast_proto::{
    ArtifactContentEncoding, ArtifactContentParams, ArtifactView, ReviewStep, ReviewTarget,
};

use crate::theme::Theme;

mod pane;

actions!(
    review_walkthrough,
    [
        NextStep,
        PreviousStep,
        NextHunk,
        PreviousHunk,
        MarkReviewed,
        ToggleMode
    ]
);
const KEY_CONTEXT: &str =
    "ReviewWalkthrough && !Input && !Composer && !MessageComposer && !PaletteSearch";

pub(crate) fn bind_keys(cx: &mut App, keymap: &crate::settings::KeymapConfig) {
    super::explanation::bind_keys(cx, keymap);
    use crate::settings::ShortcutId as S;
    for (id, action) in [
        (
            S::ReviewNextStep,
            Box::new(NextStep) as Box<dyn gpui::Action>,
        ),
        (S::ReviewPreviousStep, Box::new(PreviousStep)),
        (S::ReviewNextStepArrow, Box::new(NextStep)),
        (S::ReviewPreviousStepArrow, Box::new(PreviousStep)),
        (S::ReviewNextHunk, Box::new(NextHunk)),
        (S::ReviewPreviousHunk, Box::new(PreviousHunk)),
        (S::ReviewMarkReviewed, Box::new(MarkReviewed)),
        (S::ReviewToggleMode, Box::new(ToggleMode)),
        (S::ExplainDiff, Box::new(super::explanation::ExplainDiff)),
    ] {
        let combo = keymap.get(id);
        if combo.is_empty() {
            continue;
        }
        let combo = crate::settings::platform_combo(combo);
        let combo = if gpui::Keystroke::parse(&combo).is_ok() {
            combo
        } else {
            crate::settings::platform_combo(id.default_combo())
        };
        let predicate = Some(std::rc::Rc::new(
            gpui::KeyBindingContextPredicate::parse(KEY_CONTEXT).unwrap(),
        ));
        if let Ok(binding) = KeyBinding::load(
            &combo,
            action,
            predicate,
            false,
            None,
            &gpui::DummyKeyboardMapper,
        ) {
            cx.bind_keys([binding]);
        }
    }
}

/// Loads the chat's current review artifact and owns its diff for the lifetime
/// of the surface, including while the surface moves between hosts.
pub(crate) struct ReviewHost {
    view: Option<Entity<Walkthrough>>,
    error: Option<String>,
    state: Entity<crate::state::AppState>,
    shell: gpui::WeakEntity<crate::shell::Shell>,
    chat_id: String,
    target: Option<ReviewTarget>,
    _state_observer: Subscription,
    _shell_observer: Option<Subscription>,
    _load: Task<()>,
}

impl ReviewHost {
    /// The loaded walkthrough, for the shell's ⌘J and esc routing.
    pub(crate) fn walkthrough(&self) -> Option<&Entity<Walkthrough>> {
        self.view.as_ref()
    }

    pub(crate) fn new(
        state: Entity<crate::state::AppState>,
        chat_id: String,
        artifact: &ArtifactView,
        shell: gpui::WeakEntity<crate::shell::Shell>,
        cx: &mut Context<Self>,
    ) -> Self {
        let changes = cx.new(|cx| {
            let mut changes = Changes::for_chat(state.clone(), chat_id.clone(), cx);
            changes.explanation_shell = Some(shell.clone());
            if changes.scope == super::DiffScope::WorkingTree {
                changes.set_scope(super::DiffScope::Branch, cx);
            }
            changes
        });
        let state_observer = cx.observe(&state, |_, _, cx| cx.notify());
        let shell_observer = shell
            .upgrade()
            .map(|shell| cx.observe(&shell, |_, _, cx| cx.notify()));
        let target_device_id = (state.read(cx).local_device_id.as_deref()
            != Some(artifact.device_id.as_str()))
        .then(|| artifact.device_id.clone());
        let call = state
            .read(cx)
            .artifact_actions()
            .content(ArtifactContentParams {
                artifact_id: artifact.id.clone(),
                revision: None,
                companion: None,
                target_device_id,
            });
        let load = cx.spawn(async move |this, cx| {
            let reply = call.await;
            let _ = this.update(cx, |this, cx| {
                let review = reply.map_err(|error| error.text()).and_then(|reply| {
                    if reply.encoding != ArtifactContentEncoding::Utf8 {
                        return Err("Review content is not UTF-8".to_string());
                    }
                    serde_json::from_str::<ReviewDocument>(&reply.content)
                        .map_err(|error| format!("Invalid review: {error}"))
                });
                match review.and_then(ReviewDocument::into_review) {
                    Ok((target, review)) => {
                        this.target = Some(target.clone());
                        changes.update(cx, |changes, cx| {
                            changes.walkthrough_target = Some(target);
                            changes.ensure_review_state(cx);
                            changes.set_review_suggestions(&review.target_key, &review.head, &review.suggested_comments, cx);
                        });
                        this.view = Some(cx.new(|cx| Walkthrough::new(review, changes, cx)))
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        });
        Self {
            view: None,
            error: None,
            state,
            shell,
            chat_id,
            target: None,
            _state_observer: state_observer,
            _shell_observer: shell_observer,
            _load: load,
        }
    }
}

impl Render for ReviewHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let (Some(view), Some(target)) = (&self.view, &self.target) {
            let pr = match target {
                ReviewTarget::PullRequest {
                    repo,
                    number,
                    head_sha,
                    base_sha,
                } => Some(mast_proto::ReviewPullRequest {
                    repo: repo.clone(),
                    number: *number,
                    head_sha: head_sha.clone(),
                    base_sha: base_sha.clone(),
                }),
                ReviewTarget::Branch { .. } => None,
            };
            let cached = self.shell.upgrade().and_then(|shell| {
                pr.as_ref()
                    .and_then(|pr| shell.read(cx).cached_review_head(&self.chat_id, pr))
            });
            let stale = if let (Some(head), Some(pr)) = (cached, pr.as_ref()) {
                (!head.eq_ignore_ascii_case(&pr.head_sha)).then_some(head)
            } else if let Some(pr) = pr {
                let card = crate::artifacts::model::ReviewCard {
                    pr,
                    summary: String::new(),
                    highlights: Vec::new(),
                };
                crate::artifacts::model::review_head_drift(
                    &card,
                    self.state.read(cx).chat_ref_targets(&self.chat_id),
                )
                .map(str::to_owned)
            } else if let ReviewTarget::Branch {
                checkout_path: Some(path),
                branch: Some(branch),
                head_sha,
                ..
            } = target
            {
                let state = self.state.read(cx);
                let head = state
                    .chat_ref_targets(&self.chat_id)
                    .iter()
                    .find(|ref_target| {
                        ref_target.path == *path && ref_target.head_branch == *branch
                    })
                    .and_then(|ref_target| ref_target.head_sha.clone())
                    .or_else(|| {
                        state
                            .selected_execution_member(&self.chat_id)
                            .filter(|member| {
                                member.checkout_path == *path
                                    && member.branch.as_deref() == Some(branch)
                            })
                            .and_then(|member| member.head_sha)
                    });
                head.filter(|head| !head.eq_ignore_ascii_case(head_sha))
            } else {
                None
            };
            view.update(cx, |view, cx| {
                if view.stale_head != stale {
                    view.stale_head = stale;
                    cx.notify();
                }
            });
        }
        div()
            .size_full()
            .when_some(self.view.clone(), |el, view| el.child(view))
            .when(self.view.is_none(), |el| {
                el.child(
                    self.error
                        .clone()
                        .unwrap_or_else(|| "Loading review…".into()),
                )
            })
    }
}

/// Identifies a hunk in the displayed diff, independently of the target kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TourHunk {
    pub file: usize,
    pub hunk: usize,
    pub identity: String,
}

/// ArtifactContent normalizes legacy hashes when the reviewed commits are
/// available. An unmatched hash remains uncovered rather than guessing by line.
fn step_covers_hunk(step: &ReviewStep, file: &FileDiff, hunk: usize) -> bool {
    if step.file != file.path {
        return false;
    }
    let Some(hunk) = file.hunks.get(hunk) else {
        return false;
    };
    let identity = hunk_identity(&file.path, hunk);
    step.hunks
        .iter()
        .any(|anchor| anchor.hunk_hash.as_deref() == Some(identity.as_str()))
}

#[derive(Clone, Debug)]
pub(super) struct TourCoverage {
    pub steps: Vec<Vec<TourHunk>>,
    complete: Vec<bool>,
    pub uncovered: Vec<TourHunk>,
}

impl TourCoverage {
    pub fn new(steps: &[ReviewStep], files: &[FileDiff]) -> Self {
        let mut covered = HashSet::new();
        let complete = steps
            .iter()
            .map(|step| {
                !step.hunks.is_empty()
                    && step.hunks.iter().all(|range| {
                        let mut single = step.clone();
                        single.hunks = vec![range.clone()];
                        files.iter().any(|file| {
                            (0..file.hunks.len())
                                .any(|index| step_covers_hunk(&single, file, index))
                        })
                    })
            })
            .collect();
        let steps = steps
            .iter()
            .map(|step| {
                files
                    .iter()
                    .enumerate()
                    .flat_map(|(file_index, file)| {
                        file.hunks
                            .iter()
                            .enumerate()
                            .filter(|&(hunk_index, _)| step_covers_hunk(step, file, hunk_index)).map(move |(hunk_index, hunk)| TourHunk {
                                    file: file_index,
                                    hunk: hunk_index,
                                    identity: hunk_identity(&file.path, hunk),
                                })
                    })
                    .inspect(|hunk| {
                        covered.insert((hunk.file, hunk.hunk));
                    })
                    .collect()
            })
            .collect();
        let uncovered = files
            .iter()
            .enumerate()
            .flat_map(|(file_index, file)| {
                file.hunks.iter().enumerate().filter_map({
                    let covered = &covered;
                    move |(hunk_index, hunk)| {
                        (!covered.contains(&(file_index, hunk_index))).then(|| TourHunk {
                            file: file_index,
                            hunk: hunk_index,
                            identity: hunk_identity(&file.path, hunk),
                        })
                    }
                })
            })
            .collect();
        Self {
            steps,
            complete,
            uncovered,
        }
    }

    #[cfg(test)]
    pub fn reviewed_count(&self, viewed: &BTreeSet<String>) -> usize {
        self.steps
            .iter()
            .enumerate()
            .filter(|(index, hunks)| {
                self.complete[*index]
                    && !hunks.is_empty()
                    && hunks.iter().all(|hunk| viewed.contains(&hunk.identity))
            })
            .count()
    }
}

/// A target-independent tour component. The owner supplies the same diff and
/// viewed identities used by Changes; no state is persisted in the sidecar.
pub(crate) struct Walkthrough {
    review: TourReview,
    scope_map_risks: Arc<std::collections::HashMap<String, String>>,
    scope_map_revision: Option<String>,
    files: Arc<Vec<FileDiff>>,
    coverage: Option<TourCoverage>,
    viewed: BTreeSet<String>,
    #[allow(clippy::type_complexity)] // inline type kept as is; an alias only adds churn
    file_progress: Option<(Arc<Vec<Vec<String>>>, BTreeSet<String>, usize)>,
    seen: HashSet<String>,
    target_selected: bool,
    selected: usize,
    note_expanded: bool,
    note_height: Rc<Cell<f32>>,
    tour: bool,
    stale_head: Option<String>,
    focus: FocusHandle,
    changes: Option<Entity<Changes>>,
    _changes_observer: Option<Subscription>,
    step_input: Option<Entity<crate::composer::ComposerInput>>,
    _step_input_events: Option<Subscription>,
    step_panel: Option<super::explanation::ExplanationPanel>,
    step_task: Option<Task<()>>,
    step_cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    pane: pane::PaneState,
}

/// Presentation data independent of whether the review targets a PR or branch.
struct TourReview {
    steps: Vec<ReviewStep>,
    highlights: Vec<mast_proto::ReviewHighlight>,
    questions: Vec<serde_json::Value>,
    suggested_comments: Vec<mast_proto::ReviewSuggestedComment>,
    head: String,
    target_key: String,
    /// The pane header's target: `PR #312` or the branch name.
    label: String,
}

#[derive(serde::Deserialize)]
struct ReviewDocument {
    target: Option<ReviewTarget>,
    pr: Option<serde_json::Value>,
    steps: Vec<ReviewStep>,
    #[serde(default)]
    highlights: Vec<mast_proto::ReviewHighlight>,
    #[serde(default)]
    questions: Vec<serde_json::Value>,
    #[serde(default, rename = "suggestedComments")]
    suggested_comments: Vec<mast_proto::ReviewSuggestedComment>,
}

impl ReviewDocument {
    fn into_review(self) -> Result<(ReviewTarget, TourReview), String> {
        let target = match self.target {
            Some(target) => target,
            None => {
                let mut pr = self.pr.ok_or("Review has no target")?;
                pr.as_object_mut()
                    .ok_or("Invalid legacy review target")?
                    .insert("kind".into(), "pr".into());
                serde_json::from_value(pr)
                    .map_err(|error| format!("Invalid legacy review target: {error}"))?
            }
        };
        let head = match &target {
            ReviewTarget::PullRequest { head_sha, .. } | ReviewTarget::Branch { head_sha, .. } => {
                head_sha.clone()
            }
        };
        let target_key = target.state_key();
        let label = match &target {
            ReviewTarget::PullRequest { number, .. } => format!("PR #{number}"),
            ReviewTarget::Branch { branch, .. } => branch.clone().unwrap_or_else(|| "Branch".into()),
        };
        Ok((
            target,
            TourReview {
                steps: self.steps,
                highlights: self.highlights,
                questions: self.questions,
                suggested_comments: self.suggested_comments,
                head,
                target_key,
                label,
            },
        ))
    }
}

impl TourReview {
    /// Risk notes keyed by the file paths used by the diff viewer.
    fn risk_notes(&self) -> std::collections::HashMap<String, String> {
        let mut notes = std::collections::HashMap::new();
        for step in &self.steps {
            if !step.risk_note.trim().is_empty() {
                notes.entry(step.file.clone()).or_insert_with(|| step.risk_note.clone());
            }
        }
        notes
    }
}

fn note_body() -> gpui::Div {
    div()
        .when(true, crate::components::changes_body_text)
        .line_height(crate::typography::ui_rems(16.0))
}

fn review_question_text(question: &serde_json::Value) -> Option<String> {
    question
        .as_str()
        .or_else(|| question.get("question").and_then(|value| value.as_str()))
        .or_else(|| question.get("text").and_then(|value| value.as_str()))
        .map(str::to_owned)
}

impl Walkthrough {
    fn cancel_step_question(&mut self) {
        if let Some(cancelled) = self.step_cancelled.take() {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(task) = self.step_task.take() {
            task.detach();
        }
        self.step_panel = None;
    }

    fn ask_step(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.step_input.as_ref() else {
            return;
        };
        let question = input.read(cx).text().trim().to_owned();
        if question.is_empty() {
            return;
        }
        let Some(step) = self.review.steps.get(self.selected) else {
            return;
        };
        let Some(changes) = self.changes.as_ref() else {
            return;
        };
        let changes = changes.read(cx);
        let Some(chat_id) = changes.owner_chat_id_owned() else {
            return;
        };
        let state = changes.state.clone();
        let message = super::explanation::step_question(step, &question);
        self.cancel_step_question();
        self.step_input
            .as_ref()
            .unwrap()
            .update(cx, |input, cx| input.set_text("", cx));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.step_cancelled = Some(cancelled.clone());
        self.step_panel = Some(super::explanation::ExplanationPanel::Waiting {
            queued: false,
            chat_id: None,
        });
        let send = super::explanation::send_question(state.clone(), chat_id.clone(), message, cx);
        self.step_task = Some(cx.spawn(async move |this, cx| {
            let sent = match send.await {
                Ok(sent) => sent,
                Err(error) => {
                    if !cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = this.update(cx, |this, cx| {
                            if let Some(input) = &this.step_input
                                && input.read(cx).text().is_empty()
                            {
                                input.update(cx, |input, cx| input.set_text(question, cx));
                            }
                            this.step_panel =
                                Some(super::explanation::ExplanationPanel::Error(error));
                            cx.notify();
                        });
                    }
                    return;
                }
            };
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let watch = match this.update(cx, |this, cx| {
                this.step_panel = Some(super::explanation::ExplanationPanel::Waiting {
                    queued: sent.queued,
                    chat_id: Some(chat_id.clone()),
                });
                cx.notify();
                super::explanation::watch_question(
                    state,
                    chat_id.clone(),
                    sent.message_id,
                    cancelled.clone(),
                    cx,
                )
            }) {
                Ok(task) => task,
                Err(_) => return,
            };
            let reply = watch.await;
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.step_panel = Some(match reply {
                    Ok(text) => super::explanation::ExplanationPanel::Answer { chat_id, text },
                    Err(error) => super::explanation::ExplanationPanel::Error(error),
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn new(review: TourReview, changes: Entity<Changes>, cx: &mut Context<Self>) -> Self {
        let scope_map_risks = Arc::new(review.risk_notes());
        let scope_map_revision = Self::matching_diff_revision(&review, changes.read(cx), cx);
        let walkthrough = cx.weak_entity();
        changes.update(cx, |changes, _| {
            changes.review_walkthrough = true;
            changes.review_tour = true;
            changes.scope_map_walkthrough = Some(walkthrough);
        });
        let observer = cx.observe(&changes, |_, _, cx| cx.notify());
        let step_input = cx.new(|cx| {
            crate::composer::ComposerInput::new("Ask about this step", cx).with_single_line()
        });
        let step_events = cx.subscribe(&step_input, |this: &mut Self, _, event, cx| {
            if matches!(
                event,
                crate::composer::ComposerInputEvent::Submitted
                    | crate::composer::ComposerInputEvent::ModifiedSubmitted
            ) {
                this.ask_step(cx);
            }
        });
        Self {
            review,
            scope_map_risks,
            scope_map_revision,
            files: Arc::new(Vec::new()),
            coverage: None,
            viewed: BTreeSet::new(),
            file_progress: None,
            seen: HashSet::new(),
            target_selected: false,
            selected: 0,
            note_expanded: false,
            note_height: Rc::new(Cell::new(0.0)),
            tour: true,
            stale_head: None,
            focus: cx.focus_handle(),
            changes: Some(changes),
            _changes_observer: Some(observer),
            step_input: Some(step_input),
            _step_input_events: Some(step_events),
            step_panel: None,
            step_task: None,
            step_cancelled: None,
            pane: Default::default(),
        }
    }

    fn matching_diff_revision(review: &TourReview, changes: &Changes, cx: &App) -> Option<String> {
        let (target, head) = changes.review_identity(cx)?;
        if target != review.target_key || !head.as_deref().is_some_and(|head| head.eq_ignore_ascii_case(&review.head)) { return None; }
        let parsed = changes.parsed.as_ref()?;
        (changes.active_diff(cx).is_some_and(|diff| changes.parse_key(diff) == parsed.key)).then(|| parsed.key.clone())
    }

    pub(super) fn scope_map_risks(&self, target: &str, head: Option<&str>, revision: &str) -> Option<Arc<std::collections::HashMap<String, String>>> {
        (target == self.review.target_key && self.scope_map_revision.as_deref() == Some(revision) && head.is_some_and(|head| head.eq_ignore_ascii_case(&self.review.head))).then(|| self.scope_map_risks.clone())
    }

    fn coverage(&mut self) -> &TourCoverage {
        self.coverage
            .get_or_insert_with(|| TourCoverage::new(&self.review.steps, &self.files))
    }

    fn select_step(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.review.steps.len() {
            return;
        }
        if self.selected != index {
            self.cancel_step_question();
            self.note_expanded = false;
            self.note_height.set(0.0);
        }
        self.selected = index;
        let coverage = self.coverage().clone();
        if let (Some(changes), Some(hunk)) = (&self.changes, coverage.steps[index].first()) {
            changes.update(cx, |changes, cx| {
                changes.jump_to_hunk(hunk.file, hunk.hunk, cx)
            });
        }
        cx.notify();
    }

    fn move_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let index = if forward {
            self.selected.saturating_add(1)
        } else {
            self.selected.saturating_sub(1)
        };
        self.select_step(index, cx);
    }

    fn move_hunk(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(changes) = &self.changes {
            changes.update(cx, |changes, cx| changes.step_diff(forward, false, cx));
        }
    }

    fn toggle_mode(&mut self, cx: &mut Context<Self>) {
        self.tour = !self.tour;
        if let Some(changes) = &self.changes {
            changes.update(cx, |changes, cx| {
                changes.review_tour = self.tour;
                cx.notify();
            });
        }
        cx.notify();
    }

    fn mark_current_hunk(&mut self, cx: &mut Context<Self>) {
        if self.tour && !self.target_selected {
            return;
        }
        if let Some(changes) = &self.changes {
            changes.update(cx, |changes, cx| {
                let top = changes
                    .list
                    .logical_scroll_top()
                    .item_ix
                    .min(changes.rows.len().saturating_sub(1));
                let file = changes.rows.get(top).and_then(|row| row.file());
                let hunk = changes
                    .rows
                    .iter()
                    .take(top + 1)
                    .rev()
                    .find_map(|row| match row {
                        DiffRow::HunkHeader {
                            file: candidate,
                            hunk,
                        } if Some(*candidate as usize) == file => {
                            Some((*candidate as usize, *hunk as usize))
                        }
                        _ => None,
                    });
                if let Some((file, hunk)) = hunk {
                    changes.toggle_review_hunk(file, hunk, cx);
                }
            });
        }
    }

    fn mark_step(&mut self, cx: &mut Context<Self>) {
        if !self.target_selected {
            return;
        }
        let coverage = self.coverage().clone();
        let Some(hunks) = coverage.steps.get(self.selected) else {
            return;
        };
        if hunks.is_empty() || !coverage.complete[self.selected] {
            return;
        }
        let mark = !hunks
            .iter()
            .all(|hunk| self.viewed.contains(&hunk.identity));
        if let Some(changes) = &self.changes {
            changes.update(cx, |changes, cx| {
                let mut handled = HashSet::new();
                for hunk in hunks {
                    if handled.insert(&hunk.identity)
                        && self.viewed.contains(&hunk.identity) != mark
                    {
                        changes.toggle_review_hunk(hunk.file, hunk.hunk, cx);
                    }
                }
            });
        }
    }
}

impl Render for Walkthrough {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let controls = self
            .changes
            .as_ref()
            .map(|changes| changes.update(cx, |changes, cx| changes.render_header_controls(cx)));
        let mut draft_count = 0;
        let mut drafts: Vec<mast_proto::ReviewDraft> = Vec::new();
        if let Some(changes) = &self.changes {
            changes.update(cx, |changes, cx| changes.ensure_content(cx));
            let changes = changes.read(cx);
            if self.scope_map_revision.is_none() {
                self.scope_map_revision = Self::matching_diff_revision(&self.review, changes, cx);
            }
            if let Some(parsed) = &changes.parsed {
                if !Arc::ptr_eq(&self.files, &parsed.files) {
                    self.files = parsed.files.clone();
                    self.coverage = None;
                }
            } else if !self.files.is_empty() {
                self.files = Arc::new(Vec::new());
                self.coverage = None;
            }
            self.target_selected =
                changes.review_target.as_deref() == Some(self.review.target_key.as_str());
            if self.target_selected {
                drafts = changes.local_review_drafts.get(&self.review.target_key).cloned().unwrap_or_default();
                draft_count = drafts.len();
            }
            self.viewed = changes
                .review_state
                .as_ref()
                .filter(|state| self.target_selected && state.target == self.review.target_key)
                .map(|state| state.viewed_hunks.clone())
                .unwrap_or_default();
            if let Some(parsed) = &changes.parsed {
                let stale = self.file_progress.as_ref().is_none_or(|(identities, viewed, _)| !Arc::ptr_eq(identities, &parsed.hunk_identities) || viewed != &self.viewed);
                if stale {
                    let count = parsed.hunk_identities.iter().filter(|hunks| !hunks.is_empty() && hunks.iter().all(|id| self.viewed.contains(id))).count();
                    self.file_progress = Some((parsed.hunk_identities.clone(), self.viewed.clone(), count));
                }
            } else { self.file_progress = None; }
            self.seen = if self.target_selected {
                changes.seen_hunks.clone()
            } else {
                HashSet::new()
            };
        }
        let coverage = self.coverage().clone();
        let selected_reviewed = coverage.complete.get(self.selected).copied().unwrap_or(false)
            && coverage.steps.get(self.selected).is_some_and(|hunks| !hunks.is_empty() && hunks.iter().all(|hunk| self.viewed.contains(&hunk.identity)));
        let progress = format!(
            "{} of {} files viewed · {} {}",
            self.file_progress.as_ref().map_or(0, |(_, _, count)| *count),
            self.files.len(), draft_count, if draft_count == 1 { "draft" } else { "drafts" }
        );
        let behavior = theme.ui_style.behavior;
        // Compact lists only the current step (mockup 08).
        let listed = pane::listed_steps(self.review.steps.len(), self.selected, behavior.pane_dock);
        let mut steps = div().id("review-steps").debug_selector(|| "review-steps".into()).flex().flex_col().gap_1();
        for (index, step) in self.review.steps.iter().enumerate() {
            if !listed.contains(&index) {
                continue;
            }
            let selected = index == self.selected;
            let hunks = &coverage.steps[index];
            let reviewed = coverage.complete[index]
                && !hunks.is_empty()
                && hunks
                    .iter()
                    .all(|hunk| self.viewed.contains(&hunk.identity));
            let seen = !reviewed && hunks.iter().any(|hunk| self.seen.contains(&hunk.identity));
            steps = steps.child(
                div()
                    .id(("review-step", index))
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .when(true, |row| crate::components::walkthrough_step_row(row, &theme, selected))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.select_step(index, cx);
                    }))
                    .child(
                        div()
                            .text_color(if seen {
                                theme.text_faint
                            } else {
                                theme.text_muted
                            })
                            .child(if reviewed {
                                "✓"
                            } else if seen {
                                "·"
                            } else {
                                " "
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(crate::components::code_block::inline_code(&format!(
                                "{}. {}{}",
                                index + 1,
                                step.title,
                                if !self.files.is_empty() && !coverage.complete[index] {
                                    " · Outdated"
                                } else {
                                    ""
                                }
                            ), &theme, theme.text)),
                    )
                    .child(
                        div()
                            .text_color(match step.risk {
                                mast_proto::ReviewRisk::High => theme.danger,
                                mast_proto::ReviewRisk::Med => theme.warning,
                                _ => theme.text_muted,
                            })
                            .child("•"),
                    ),
            );
            // Guided: the step's note under every step, with its hunk count.
            if behavior.detail_columns {
                steps = steps.child(
                    div()
                        .id(("review-step-detail", index))
                        .pl(px(22.0))
                        .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
                        .text_color(theme.text_faint)
                        .child(format!(
                            "{}{}",
                            pane::count_label(hunks.len(), "hunk", "hunks", true),
                            if step.what.trim().is_empty() { String::new() } else { format!(" · {}", step.what.trim()) }
                        )),
                );
            }
        }
        let mut uncovered = div()
            .id("review-uncovered")
            .debug_selector(|| "review-uncovered".into())
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_color(theme.text_muted).child("Not in the tour"));
        for hunk in &coverage.uncovered {
            let (file, index) = (hunk.file, hunk.hunk);
            uncovered = uncovered.child(
                div()
                    .id(gpui::SharedString::from(format!(
                        "uncovered-hunk-{file}-{index}"
                    )))
                    .cursor_pointer()
                    .when(true, |el| crate::components::review_text_action(el, &theme))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(changes) = &this.changes {
                            changes.update(cx, |changes, cx| changes.jump_to_hunk(file, index, cx));
                        }
                    }))
                    .child(format!(
                        "{}  {}",
                        self.files[file].path, self.files[file].hunks[index].header
                    )),
            );
        }
        let note = self.review.steps.get(self.selected).map(|step| {
            let note_content = crate::components::walkthrough_note_content(
                step.what.clone(), step.why.clone(), step.risk_note.clone(),
                self.note_height.clone(), cx.entity_id(), &theme,
            );
            let clamped_height = f32::from(crate::typography::ui_rems(64.0).to_pixels(window.rem_size()));
            div()
                .id("review-note")
                .debug_selector(|| "review-note".into())
                .flex()
                .flex_col()
                .gap_2()
                .when(true, crate::components::changes_body_text)
                .when(true, |el| crate::components::walkthrough_guidance(el, &theme, |el| {
                    el.child(format!(
                        "Step {} of {}",
                        self.selected + 1,
                        self.review.steps.len()
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .id("review-previous-step")
                                    .cursor_pointer()
                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                    .child(crate::components::review_action_label("Previous", &theme))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.move_step(false, cx)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("review-next-step")
                                    .cursor_pointer()
                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                    .child(crate::components::review_action_label("Next", &theme))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.move_step(true, cx)),
                                    ),
                            ),
                    )
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .when(true, |el| crate::components::walkthrough_title(el, &theme))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(crate::components::code_block::inline_code_weighted(&crate::components::walkthrough_heading(&step.title, &theme), &theme, theme.text, gpui::FontWeight::SEMIBOLD)),
                        )
                        .child(
                            div()
                                .id("review-risk")
                                .px_2()
                                .when(true, |el| crate::components::walkthrough_chip(el, &theme))
                                .text_color(theme.text_muted)
                                .child(format!("{:?}", step.risk)),
                        ),
                )
                .child(
                    note_body()
                        .id("review-note-body")
                        .debug_selector(|| "review-note-body".into())
                        .flex()
                        .flex_col()
                        .gap_1()
                        .when(!self.note_expanded, |el| {
                            el.max_h(crate::typography::ui_rems(64.0)).overflow_hidden()
                        })
                        .child(note_content),
                )
                .when(crate::components::walkthrough_note_more_visible(&theme, self.note_expanded, self.note_height.get(), clamped_height), |el| el.child(
                    div()
                        .id("review-note-more")
                        .debug_selector(|| "review-note-more".into())
                        .cursor_pointer()
                        .text_color(theme.text_muted)
                        .when(true, |el| crate::components::walkthrough_note_more(el, &theme))
                        .child(if self.note_expanded { "Less" } else { "More" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.note_expanded = !this.note_expanded;
                            cx.notify();
                        })),
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .children(step.tags.iter().map(|tag| {
                            div()
                                .px_2()
                                .when(true, |el| crate::components::walkthrough_chip(el, &theme))
                                .text_color(theme.text_muted)
                                .child(tag.clone())
                        })),
                )
                .when(!self.review.highlights.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(theme.text_muted)
                            .text_size(crate::typography::ui_rems(11.0))
                            .child(crate::components::walkthrough_section_label("HIGHLIGHTS", &theme)),
                    )
                    .children(self.review.highlights.iter().map(|highlight| {
                        div()
                            .text_color(theme.text_muted)
                            .child(crate::components::code_block::inline_code(&highlight.text, &theme, theme.text_muted))
                    }))
                })
                .when(!self.review.questions.is_empty(), |el| {
                    el.child(
                        div()
                            .text_color(theme.text_muted)
                            .text_size(crate::typography::ui_rems(11.0))
                            .child(crate::components::walkthrough_section_label("QUESTIONS", &theme)),
                    )
                    .children(
                        self.review
                            .questions
                            .iter()
                            .filter_map(review_question_text)
                            .map(|question| div().text_color(theme.text_muted).child(crate::components::code_block::inline_code(&question, &theme, theme.text_muted))),
                    )
                })
                .when_some(self.step_input.clone(), |el, input| {
                    el.child(
                        div()
                            .id("review-step-question")
                            .flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(input))
                            .child(
                                div()
                                    .id("review-step-ask")
                                    .cursor_pointer()
                                    .when(true, |el| crate::components::review_text_action(el, &theme))
                                    .child(crate::components::review_action_label("Ask", &theme))
                                    .on_click(cx.listener(|this, _, _, cx| this.ask_step(cx))),
                            ),
                    )
                })
                .when_some(self.step_panel.as_ref(), |el, panel| {
                    let (label, chat_id, waiting) = match panel {
                        super::explanation::ExplanationPanel::Waiting { queued, chat_id } => (
                            if *queued {
                                "Queued".to_owned()
                            } else {
                                "Waiting for reply…".to_owned()
                            },
                            chat_id.clone(),
                            true,
                        ),
                        super::explanation::ExplanationPanel::Answer { chat_id, text } => {
                            (text.clone(), Some(chat_id.clone()), false)
                        }
                        super::explanation::ExplanationPanel::Error(error) => {
                            (error.clone(), None, false)
                        }
                    };
                    let mut reply = div()
                        .id("review-step-reply")
                        .debug_selector(|| "review-step-reply".into())
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(label);
                    if waiting {
                        reply = reply.child(crate::components::changes_loading(&theme, "step-question-spinner", cx.entity_id(), cx));
                    }
                    if let Some(chat_id) = chat_id {
                        reply = reply.child(
                            div()
                                .id("review-step-open-chat")
                                .cursor_pointer()
                                .when(true, |el| crate::components::review_text_action(el, &theme))
                                .child(crate::components::review_action_label("Open in chat", &theme))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(changes) = &this.changes {
                                        changes.update(cx, |changes, cx| {
                                            changes.open_explanation_chat(chat_id.clone(), cx)
                                        });
                                    }
                                })),
                        );
                    }
                    reply = reply.child(
                        div()
                            .id("review-step-close")
                            .cursor_pointer()
                            .when(true, |el| crate::components::review_text_action(el, &theme))
                            .child(crate::components::review_action_label(if waiting { "Cancel" } else { "Close" }, &theme))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_step_question();
                                cx.notify();
                            })),
                    );
                    el.child(reply)
                })
                .child(
                    div()
                        .id("review-mark-step")
                        .cursor_pointer()
                        .when(true, |el| crate::components::walkthrough_review_action(el, &theme, selected_reviewed))
                        .child(crate::components::review_action_label("Mark reviewed", &theme))
                        .on_click(cx.listener(|this, _, _, cx| this.mark_step(cx))),
                )
        });
        let stale = self.stale_head.clone().map(|head| {
            div()
                .id("review-stale")
                .debug_selector(|| "review-stale".into())
                .p_2()
                .rounded(px(theme.ui_style.tokens.control_radius.unwrap_or(crate::surface_chrome::CONTROL_RADIUS)))
                .border_1()
                .border_color(theme.warning)
                .text_color(theme.warning)
                .child(pane::stale_text(&self.review.head, &head, behavior.detail_columns))
        });
        let hints = crate::components::walkthrough_hints(div(), &theme, |view| {
            let keymap = crate::settings::current(cx).keymap;
            view.child(
                div().flex().gap(px(Theme::SPACE_SM)).children(
                    [
                        (crate::settings::ShortcutId::ReviewPreviousStep, "Previous"),
                        (crate::settings::ShortcutId::ReviewNextStep, "Next"),
                        (crate::settings::ShortcutId::ReviewMarkReviewed, "Reviewed"),
                    ]
                    .into_iter()
                    .filter_map(|(id, label)| {
                        crate::work_outline::hints::shortcut_combo(&keymap, id).map(|combo| {
                            div()
                                .flex()
                                .items_center()
                                .gap(px(Theme::SPACE_XS))
                                .child(crate::work_outline::hints::kbd_chip(&theme, &combo))
                                .child(label)
                        })
                    }),
                ),
            )
        });
        let progress_row = div()
            .id("review-progress")
            .debug_selector(|| "review-progress".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_color(theme.text_muted)
            .when(true, |el| crate::components::walkthrough_progress(el, &theme))
            .child(
                div()
                    .flex().items_center()
                    .child(div().id("review-mode-tour").cursor_pointer().when(true, |el| crate::components::walkthrough_segment(el, &theme, self.tour)).child("Tour")
                        .on_click(cx.listener(|this, _, window, cx| { window.focus(&this.focus, cx); if !this.tour { this.toggle_mode(cx); } })))
                    .child(div().id("review-mode").cursor_pointer().when(true, |el| crate::components::walkthrough_segment(el, &theme, !self.tour)).child("All changes")
                        .on_click(cx.listener(|this, _, window, cx| { window.focus(&this.focus, cx); if this.tour { this.toggle_mode(cx); } }))),
            )
            .child(crate::components::walkthrough_progress_label(progress, &theme));
        let words = behavior.detail_columns;
        let walkthrough_header = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(crate::typography::ui_rems(crate::typography::CAPTION_SIZE))
            .text_color(theme.text_faint)
            .child("Walkthrough")
            .child(crate::components::table_parts::chip(
                &theme,
                pane::count_label(self.review.steps.len(), "step", "steps", words),
                None,
            ))
            .child(crate::components::table_parts::chip(
                &theme,
                pane::count_label(pane::risk_count(&self.review.steps), "risk", "risks", words),
                pane::risk_tone(pane::risk_count(&self.review.steps), theme.warning),
            ));
        let pane_header = self.pane_header(&theme, cx);
        let sections = self.review_sections(&drafts, &theme, cx);
        let pane_body = div()
            .id("review-pane-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .children(crate::components::help_card(
                "review-walkthrough",
                "Walkthrough",
                crate::guided_help::WALKTHROUGH_CARD,
                &theme,
                cx,
            ))
            .when(!self.target_selected && self.changes.is_some(), |view| {
                view.child(
                    div().flex().flex_col().gap(px(Theme::SPACE_MD))
                        .text_color(theme.text_muted)
                        .child("Select the review target in Changes to track progress."),
                )
            })
            .children(stale)
            .child(progress_row)
            .when(self.tour, |el| {
                el.child(walkthrough_header)
                    .child(steps)
                    .children(note)
                    .child(uncovered)
            })
            .child(hints)
            .children(sections);
        let pane = div()
            .size_full()
            .flex()
            .flex_col()
            .child(pane_header)
            .child(pane_body)
            .into_any_element();
        let diff = self.changes.clone().map(|changes| {
            div()
                .size_full()
                .flex()
                .flex_col()
                .when_some(controls, |view, controls| {
                    view.child(crate::surface_chrome::toolbar(&theme).child(controls))
                })
                .child(div().flex_1().min_h_0().child(changes))
                .into_any_element()
        });
        let layout = self.layout(diff, pane, &theme, cx);
        div()
            .id("review-walkthrough")
            .track_focus(&self.focus)
            .key_context("ReviewWalkthrough")
            .on_action(cx.listener(|this, _: &NextStep, _, cx| this.move_step(true, cx)))
            .on_action(cx.listener(|this, _: &PreviousStep, _, cx| this.move_step(false, cx)))
            .on_action(cx.listener(|this, _: &NextHunk, _, cx| this.move_hunk(true, cx)))
            .on_action(cx.listener(|this, _: &PreviousHunk, _, cx| this.move_hunk(false, cx)))
            .on_action(cx.listener(|this, _: &MarkReviewed, _, cx| this.mark_current_hunk(cx)))
            .on_action(cx.listener(|this, _: &ToggleMode, _, cx| this.toggle_mode(cx)))
            .on_action(
                cx.listener(|this, _: &super::explanation::ExplainDiff, _, cx| {
                    if let Some(changes) = &this.changes {
                        changes.update(cx, |changes, cx| changes.explain_focused_hunk(cx));
                    }
                }),
            )
            .size_full()
            .when(true, crate::components::changes_body_text)
            .text_color(theme.text)
            // No fill: the host paints the page background; the pane paints
            // its own fill (D-70).
            .flex()
            .flex_col()
            .child(div().flex_1().min_h_0().w_full().child(layout))
            // The Guided What / How / Use strip runs under the diff and pane.
            .children(crate::components::learn_strip(&crate::guided_help::REVIEW, &theme, cx))
    }
}

#[cfg(feature = "snapshot")]
pub(crate) fn snapshot_fixture(cx: &mut App) -> Entity<impl Render + use<>> {
    snapshot_fixture_with_changes(std::env::var_os("MAST_SNAPSHOT_POPULATED_CHANGES").is_some(), cx)
}

#[cfg(feature = "snapshot")]
pub(crate) fn snapshot_fixture_with_changes(populated: bool, cx: &mut App) -> Entity<Walkthrough> {
    // The populated fixture walks every file of its diff, so Compact's
    // current-step list and the risk chip have several steps to show; the
    // bare one keeps its single step for the macOS baselines.
    let extra_steps = if populated {
        r#",{"id":"s2","title":"Check the model rename","file":"src/model.rs",
        "hunks":[{"newStart":1,"newEnd":1}],"what":"Rename the model text",
        "why":"Match the new wording","risk":"med","riskNote":"Callers may match the old text","tags":[]},
        {"id":"s3","title":"Read the README update","file":"README.md",
        "hunks":[{"newStart":1,"newEnd":1}],"what":"Refresh the summary",
        "why":"Describe the new flow","risk":"none","riskNote":"","tags":[]}"#
    } else {
        ""
    };
    let document: ReviewDocument = serde_json::from_str(&format!(r#"{{
        "pr":{{"repo":"o/r","number":1,"headSha":"a","baseSha":"b"}},
        "steps":[{{"id":"s1","title":"Review the data flow","file":"src/hooks/decorated/main.rs",
        "hunks":[{{"newStart":3,"newEnd":5}}],"what":"Update the request handler",
        "why":"Keep the view synchronized","risk":"low","riskNote":"Check error handling","tags":[]}}{extra_steps}],
        "highlights":[],"questions":[]
    }}"#)).unwrap();
    let (_, review) = document.into_review().unwrap();
    let changes = populated.then(|| super::snapshot_populated_changes(cx));
    if let Some(changes) = &changes {
        changes.update(cx, |changes, cx| {
            changes.review_walkthrough = true;
            changes.review_tour = true;
            changes.pinned_cwd = None;
            changes.scope = super::DiffScope::Branch;
            changes.owner = Some(super::ChangesTarget {
                chat_id: "preview".into(), device_id: "local".into(), cwd: Some("/snapshot".into()),
                checkout_id: None, branch: Some("preview".into()), unconfirmed: None, exact_checkout: false,
                range: Some(crate::work_outline::execution::RefRange { label: "preview".into(), head_branch: "preview".into(),
                    head_ref: "refs/heads/preview".into(), head_sha: Some("a".into()), pr_url: Some("https://github.com/o/r/pull/1".into()),
                    base_branch: "main".into(), base_ref: "refs/heads/main".into() }),
            });
            if let Some(diff) = &changes.scoped {
                let key = changes.parse_key(diff);
                if let Some(parsed) = &mut changes.parsed { parsed.key = key.clone(); }
                if let Some(slot) = changes.highlights.get_mut("src/hooks/decorated/main.rs") { slot.fingerprint = super::hash64(&[&key, "src/hooks/decorated/main.rs"]); }
            }
            let target = review.target_key.clone();
            changes.review_target = Some(target.clone());
            changes.review_state = Some(mast_proto::DiffReviewState { target: target.clone(), head_sha: Some("a".into()), ..Default::default() });
            if let Some(identity) = changes.parsed.as_ref().and_then(|parsed| parsed.hunk_identities.first()).and_then(|hunks| hunks.first()).cloned() {
                changes.review_state.as_mut().unwrap().viewed_hunks.insert(identity);
            }
            changes.review_status_checked = Some(std::time::Instant::now());
            changes.local_review_drafts.insert(target.clone(), Vec::new());
            if let Some(mut draft) = changes.new_local_draft(&target, "src/hooks/decorated/main.rs", super::CommentSide::New, 4) {
                draft.body = "Could `new()` preserve the existing error?".into();
                changes.local_review_drafts.get_mut(&target).unwrap().push(draft);
            }
            changes.review_threads = vec![mast_proto::ReviewThread {
                id: "preview-thread".into(), path: "src/hooks/decorated/main.rs".into(), line: Some(4),
                side: Some(mast_proto::ReviewSide::Right), outdated: false, resolved: true,
                comments: vec![mast_proto::ReviewThreadComment { id: "preview-comment".into(), author: "reviewer".into(), body: "The fallback looks good.".into() }],
            }];
            changes.review_thread_index = super::review_drafts::ThreadIndex::new(&changes.review_threads);
            changes.collapsed_review_threads.insert("preview-thread".into());
            changes.review_thread_index.collapse(0);
            changes.rebuild_draft_index(cx);
            if let Some(hash) = changes.parsed.as_ref().and_then(|parsed| parsed.hunk_identities.first()).and_then(|hunks| hunks.first()).cloned() {
                changes.suggestion_dispositions_target = Some(target.clone());
                changes.set_review_suggestions(&target, "a", &[mast_proto::ReviewSuggestedComment {
                    id: Some("preview-suggestion".into()),
                    anchor: mast_proto::ReviewAnchor { file: "src/hooks/decorated/main.rs".into(), side: mast_proto::ReviewSide::Right, start_line: 4, end_line: 4, hunk_hash: Some(hash) },
                    body: "Consider covering the failure case.".into(), severity: "low".into(), suggestion: None,
                }], cx);
                changes.refresh_suggestion_head(Some("a".into()), cx);
            }
            changes.refresh_thread_rows(cx);
        });
    }
    cx.new(|cx| Walkthrough {
        scope_map_risks: Arc::new(review.risk_notes()), scope_map_revision: None, review, files: Arc::new(Vec::new()), coverage: None,
        viewed: BTreeSet::new(), file_progress: None, seen: HashSet::new(), target_selected: true,
        selected: 0, note_expanded: false, note_height: Rc::new(Cell::new(0.0)), tour: true, stale_head: None,
        focus: cx.focus_handle(), changes, _changes_observer: None,
        step_input: None, _step_input_events: None, step_panel: None,
        step_task: None, step_cancelled: None, pane: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::*;
    use mast_proto::ReviewSidecar;

    impl From<ReviewSidecar> for TourReview {
        fn from(sidecar: ReviewSidecar) -> Self {
            Self {
                steps: sidecar.steps,
                highlights: sidecar.highlights,
                questions: sidecar.questions,
                suggested_comments: sidecar.suggested_comments,
                head: sidecar.pr.head_sha,
                target_key: "pr:o/r#1".into(),
                label: "PR #1".into(),
            }
        }
    }

    fn fixture() -> (ReviewSidecar, Vec<FileDiff>) {
        let mut review: ReviewSidecar = serde_json::from_str(
            r#"{
          "schema":"mast.review/v1", "pr":{"repo":"o/r","number":1,"headSha":"a","baseSha":"b"},
          "summary":"Summary", "steps":[{"id":"s1","title":"First", "file":"a.rs",
          "hunks":[{"newStart":1,"newEnd":1}], "what":"Change", "why":"Reason",
          "risk":"low", "riskNote":"Check it", "tags":[]}],
          "highlights":[], "questions":[], "suggestedComments":[]
        }"#,
        )
        .unwrap();
        let files = parse_patch(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n@@ -9 +9 @@\n-before\n+after\n",
        );
        review.steps[0].hunks[0].hunk_hash = Some(hunk_identity("a.rs", &files[0].hunks[0]));
        (review, files)
    }

    #[gpui::test]
    fn scope_map_risk_outline_tracks_walkthrough_revision(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| { gpui_base::init(cx); cx.set_global(Theme::dark()); });
        let (changes, vcx) = cx.add_window_view(|_, cx| {
            let state = cx.new(|_| crate::state::AppState::new());
            Changes::for_checkout(state, "/repo".into(), cx)
        });
        let target = ReviewTarget::Branch { repo: Some("o/r".into()), checkout_path: Some("/repo".into()), branch: Some("feature".into()), base_ref: Some("main".into()), base_sha: None, head_sha: "a".into() };
        changes.update(vcx, |changes, cx| {
            changes.owner = Some(ChangesTarget { chat_id: "chat".into(), device_id: "local".into(), cwd: Some("/repo".into()), checkout_id: Some("checkout".into()), branch: Some("feature".into()), unconfirmed: None, exact_checkout: false, range: Some(crate::work_outline::execution::RefRange { label: "feature".into(), head_branch: "feature".into(), head_ref: "feature".into(), head_sha: Some("a".into()), pr_url: None, base_branch: "main".into(), base_ref: "main".into() }) });
            changes.scope = DiffScope::Range;
            changes.walkthrough_target = Some(target.clone());
            let patch = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -1 +1 @@\n-old\n+new\n";
            let diff = CheckoutDiff { checkout_id: "checkout".into(), device_id: "local".into(), cwd: "/repo".into(), patch: patch.into(), files: Vec::new(), submodules: Vec::new(), additions: 2, deletions: 2, truncated: false, checksum: "risk-test".into(), updated_at: chrono::Utc::now() };
            let key = changes.parse_key(&diff);
            let (files, origins, submodules, layout) = parse_diff_tree(patch, &[]);
            changes.parsed = Some(ParsedDiff { key, truncated: false, additions: 2, deletions: 2, file_count: 2, horizontal: files.iter().map(FileHorizontalState::new).collect(), hunk_identities: Arc::new(hunk_identities(&files)), files: Arc::new(files), origins: Arc::new(origins), submodules: Arc::new(submodules), layout: Arc::new(layout) });
            changes.scoped = Some(diff);
            changes.scope_map_selected = true;
            changes.refresh_scope_map_data();
            changes.scope_map_resize(224.0, 320.0, cx);
            changes.reflatten(cx);
        });
        let (sidecar, _) = fixture();
        let mut review: TourReview = sidecar.into();
        review.target_key = target.state_key();
        let tour = vcx.update(|_, cx| cx.new(|cx| Walkthrough::new(review, changes.clone(), cx)));
        changes.update(vcx, |changes, cx| { changes.review_tour = false; cx.notify(); });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("scope-map-file-0-unviewed-risk").is_some());
        assert!(vcx.debug_bounds("scope-map-file-1-unviewed-no-risk").is_some());
        changes.update(vcx, |changes, cx| { changes.owner.as_mut().unwrap().range.as_mut().unwrap().head_sha = Some("new-head".into()); cx.notify(); });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("scope-map-file-0-unviewed-no-risk").is_some());
        drop(tour);
    }

    #[test]
    fn note_body_uses_secondary_text_size() {
        let mut body = note_body();
        let mut secondary = div().when(true, crate::components::changes_body_text);
        assert_eq!(
            body.style().text.font_size,
            secondary.style().text.font_size
        );
    }

    #[test]
    fn review_questions_accept_string_and_object_text() {
        assert_eq!(
            review_question_text(&serde_json::json!("Why?")),
            Some("Why?".into())
        );
        assert_eq!(
            review_question_text(&serde_json::json!({"question": "How?"})),
            Some("How?".into())
        );
    }

    #[test]
    fn review_document_preserves_highlights_and_questions() {
        let (mut review, _) = fixture();
        review.highlights.push(
            serde_json::from_value(serde_json::json!({
                "kind": "risk", "severity": "high", "text": "Check migration",
                "anchor": {"file": "a.rs", "side": "right", "startLine": 1, "endLine": 1}
            }))
            .unwrap(),
        );
        review.questions.push(serde_json::json!("Is this safe?"));
        let document: ReviewDocument =
            serde_json::from_value(serde_json::to_value(review).unwrap()).unwrap();
        let (_, tour) = document.into_review().unwrap();
        assert_eq!(tour.highlights[0].text, "Check migration");
        assert_eq!(
            review_question_text(&tour.questions[0]).as_deref(),
            Some("Is this safe?")
        );
    }

    #[test]
    fn coverage_and_progress_use_manual_hunk_marks() {
        let (review, files) = fixture();
        let coverage = TourCoverage::new(&review.steps, &files);
        assert_eq!(coverage.steps[0].len(), 1);
        assert_eq!(coverage.uncovered.len(), 1);
        let mut viewed = BTreeSet::new();
        assert_eq!(coverage.reviewed_count(&viewed), 0);
        viewed.insert(coverage.steps[0][0].identity.clone());
        assert_eq!(coverage.reviewed_count(&viewed), 1);
        assert_eq!(coverage.uncovered[0].hunk, 1);
    }

    #[test]
    fn shared_hash_survives_moved_lines_and_rejects_changed_hunks() {
        let (mut review, files) = fixture();
        review.steps[0].hunks[0].hunk_hash = Some(hunk_identity("a.rs", &files[0].hunks[0]));
        let moved = parse_patch(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -50 +50 @@\n-old\n+new\n",
        );
        let changed = parse_patch(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+different\n",
        );
        assert_eq!(TourCoverage::new(&review.steps, &moved).steps[0].len(), 1);
        let coverage = TourCoverage::new(&review.steps, &changed);
        assert!(coverage.steps[0].is_empty());
        assert_eq!(coverage.uncovered.len(), 1);
    }

    #[test]
    fn branch_document_needs_no_placeholder_pr() {
        let document: ReviewDocument = serde_json::from_str(r#"{"target":{"kind":"branch","checkoutPath":"/repo","branch":"feature","headSha":"abc"},"steps":[]}"#).unwrap();
        let (target, review) = document.into_review().unwrap();
        assert!(matches!(target, ReviewTarget::Branch { .. }));
        assert_eq!(review.head, "abc");
    }

    #[test]
    fn missing_anchor_cannot_count_as_reviewed() {
        let (mut review, files) = fixture();
        review.steps[0].hunks.push(mast_proto::ReviewHunk {
            new_start: 50,
            new_end: 51,
            hunk_hash: None,
        });
        let coverage = TourCoverage::new(&review.steps, &files);
        let viewed = coverage.steps[0]
            .iter()
            .map(|hunk| hunk.identity.clone())
            .collect();
        assert_eq!(coverage.reviewed_count(&viewed), 0);
    }

    #[test]
    fn unnormalized_hash_does_not_match_by_line_number() {
        let (mut review, files) = fixture();
        review.steps[0].hunks[0].hunk_hash = Some("legacy-hash".into());
        let coverage = TourCoverage::new(&review.steps, &files);
        assert!(coverage.steps[0].is_empty());
        assert_eq!(coverage.uncovered.len(), 2);
    }

    #[test]
    fn review_shortcut_defaults_are_valid() {
        use crate::settings::ShortcutId as S;
        for id in [
            S::ReviewNextStep,
            S::ReviewPreviousStep,
            S::ReviewNextStepArrow,
            S::ReviewPreviousStepArrow,
            S::ReviewNextHunk,
            S::ReviewPreviousHunk,
            S::ReviewMarkReviewed,
            S::ReviewToggleMode,
        ] {
            assert!(
                gpui::Keystroke::parse(&crate::settings::platform_combo(id.default_combo()))
                    .is_ok(),
                "{id:?}"
            );
        }
    }

    /// The review pane in a narrow page (the right sidebar) stacks above
    /// the diff at full width; a wide page keeps it beside the diff.
    #[cfg(feature = "snapshot")]
    #[gpui::test]
    fn a_narrow_page_stacks_the_review_pane_over_the_diff(cx: &mut gpui::TestAppContext) {
        struct Host(Entity<Walkthrough>);
        impl Render for Host {
            fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.0.clone())
            }
        }
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::light());
        });
        let (_, vcx) = cx.add_window_view(|_, cx| Host(snapshot_fixture_with_changes(true, cx)));
        let pane_width = |vcx: &mut gpui::VisualTestContext, width: f32| {
            vcx.simulate_resize(gpui::size(px(width), px(800.0)));
            for _ in 0..3 {
                vcx.update(|window, cx| window.draw(cx).clear());
                vcx.run_until_parked();
            }
            f32::from(vcx.debug_bounds("review-pane").expect("review pane").size.width)
        };
        assert!(pane_width(vcx, 600.0) > 560.0, "the narrow page stacks the pane at full width");
        assert!((pane_width(vcx, 1200.0) - pane::PANE_WIDTH).abs() < 2.0, "a wide page keeps it beside the diff");
        assert!(pane_width(vcx, 600.0) > 560.0, "narrowing again stacks it again");
    }

    #[gpui::test]
    fn walkthrough_renders_step_note_and_coverage(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::dark());
        });
        let (mut review, files) = fixture();
        review.steps[0].what = "Long note ".repeat(30);
        let review: TourReview = review.into();
        let scope_map_risks = Arc::new(review.risk_notes());
        let (view, vcx) = cx.add_window_view(|_, cx| Walkthrough {
            review,
            scope_map_risks,
            scope_map_revision: Some("revision".into()),
            files: Arc::new(files),
            coverage: None,
            viewed: BTreeSet::new(),
            file_progress: None,
            seen: HashSet::new(),
            target_selected: true,
            selected: 0,
            note_expanded: false,
            note_height: Rc::new(Cell::new(0.0)),
            tour: true,
            stale_head: None,
            focus: cx.focus_handle(),
            changes: None,
            _changes_observer: None,
            step_input: None,
            _step_input_events: None,
            step_panel: None,
            step_task: None,
            step_cancelled: None,
            pane: Default::default(),
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        view.read_with(vcx, |view, _| {
            assert!(view.scope_map_risks(&view.review.target_key, Some(&view.review.head), "revision").is_some());
            assert!(view.scope_map_risks(&view.review.target_key, Some("different-head"), "revision").is_none());
            assert!(view.scope_map_risks("different-target", Some(&view.review.head), "revision").is_none());
            assert!(view.scope_map_risks(&view.review.target_key, Some(&view.review.head), "other-revision").is_none());
        });
        assert!(vcx.debug_bounds("review-progress").is_some());
        assert!(vcx.debug_bounds("review-note").is_some());
        let collapsed = vcx.debug_bounds("review-note-body").unwrap().size.height;
        let more = vcx.debug_bounds("review-note-more").unwrap().center();
        vcx.simulate_click(more, gpui::Modifiers::default());
        assert!(view.read_with(vcx, |view, _| view.note_expanded));
        vcx.update(|window, cx| window.draw(cx).clear());
        let expanded = vcx.debug_bounds("review-note-body").unwrap().size.height;
        assert!(expanded > collapsed);
        let more = vcx.debug_bounds("review-note-more").unwrap().center();
        vcx.simulate_click(more, gpui::Modifiers::default());
        assert!(!view.read_with(vcx, |view, _| view.note_expanded));
        assert!(vcx.debug_bounds("review-uncovered").is_some());
        assert!(vcx.debug_bounds("review-stale").is_none());
        view.update(vcx, |view, cx| {
            view.stale_head = Some("def456789".into());
            cx.notify();
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("review-stale").is_some());
        view.update(vcx, |view, cx| {
            view.stale_head = None;
            view.step_panel = Some(super::super::explanation::ExplanationPanel::Answer {
                chat_id: "chat".into(),
                text: "A short answer".into(),
            });
            cx.notify();
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        assert!(vcx.debug_bounds("review-step-reply").is_some());
    }

    #[gpui::test]
    fn step_question_sends_identity_and_hunks_to_review_chat(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::dark());
        });
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let (review, _) = fixture();
        let (view, vcx) = cx.add_window_view(|_, cx| {
            let state = cx.new(|_| {
                let mut state = crate::state::AppState::new();
                state.work_outline_actions_override =
                    Some(crate::work_outline::WorkOutlineActions::scripted(Arc::new(
                        move |method, params| {
                            recorded.lock().unwrap().push((method.to_owned(), params));
                            Ok(serde_json::json!({"id":"message"}))
                        },
                    )));
                state
            });
            let changes = cx.new(|cx| {
                let mut changes = Changes::new(state, cx);
                changes.owner = Some(super::super::ChangesTarget {
                    chat_id: "review-chat".into(),
                    device_id: "local".into(),
                    cwd: None,
                    checkout_id: None,
                    branch: None,
                    unconfirmed: None,
                    exact_checkout: false,
                    range: None,
                });
                changes
            });
            Walkthrough::new(review.into(), changes, cx)
        });
        view.update(vcx, |view, cx| {
            view.step_input
                .as_ref()
                .unwrap()
                .update(cx, |input, cx| input.set_text("Why now?", cx));
            view.ask_step(cx);
        });
        vcx.run_until_parked();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, mast_rpc::methods::QUEUE_MESSAGE);
        assert_eq!(calls[0].1["chatId"], "review-chat");
        let text = calls[0].1["text"].as_str().unwrap();
        assert!(text.contains("s1: First"));
        assert!(text.contains("Hunks:"));
        assert!(text.ends_with("Why now?"));
    }

    #[gpui::test]
    fn review_keys_follow_the_persisted_binding(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::dark());
            let keymap = crate::settings::KeymapConfig {
                review_next_step: "x".into(),
                ..Default::default()
            };
            bind_keys(cx, &keymap);
        });
        let (mut review, files) = fixture();
        let mut second = review.steps[0].clone();
        second.id = "s2".into();
        review.steps.push(second);
        let (view, vcx) = cx.add_window_view(|_, cx| Walkthrough {
            review: review.into(),
            scope_map_risks: Arc::default(),
            scope_map_revision: None,
            files: Arc::new(files),
            coverage: None,
            viewed: BTreeSet::new(),
            file_progress: None,
            seen: HashSet::new(),
            target_selected: true,
            selected: 0,
            note_expanded: false,
            note_height: Rc::new(Cell::new(0.0)),
            tour: true,
            stale_head: None,
            focus: cx.focus_handle(),
            changes: None,
            _changes_observer: None,
            step_input: None,
            _step_input_events: None,
            step_panel: None,
            step_task: None,
            step_cancelled: None,
            pane: Default::default(),
        });
        vcx.update(|window, cx| {
            let focus = view.read(cx).focus.clone();
            window.focus(&focus, cx);
            window.draw(cx).clear();
        });
        vcx.simulate_keystrokes("n");
        assert_eq!(view.read_with(vcx, |view, _| view.selected), 0);
        vcx.simulate_keystrokes("x");
        assert_eq!(view.read_with(vcx, |view, _| view.selected), 1);
        vcx.simulate_keystrokes("t");
        assert!(!view.read_with(vcx, |view, _| view.tour));
    }

    #[gpui::test]
    fn esc_closes_the_open_pane_in_minimal_but_cmd_j_stays_compact_only(
        cx: &mut gpui::TestAppContext,
    ) {
        let layout = |label: &str| {
            *crate::ui_style::UiLayout::ALL
                .iter()
                .find(|layout| layout.label().eq_ignore_ascii_case(label))
                .expect("layout")
        };
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::dark());
            crate::ui_style::init_with_layout(
                crate::ui_style::UiStyleId::ALL[0],
                layout("minimal"),
                cx,
            );
        });
        let (review, files) = fixture();
        let (view, vcx) = cx.add_window_view(|_, cx| Walkthrough {
            review: review.into(),
            scope_map_risks: Arc::default(),
            scope_map_revision: None,
            files: Arc::new(files),
            coverage: None,
            viewed: BTreeSet::new(),
            file_progress: None,
            seen: HashSet::new(),
            target_selected: true,
            selected: 0,
            note_expanded: false,
            note_height: Rc::new(Cell::new(0.0)),
            tour: true,
            stale_head: None,
            focus: cx.focus_handle(),
            changes: None,
            _changes_observer: None,
            step_input: None,
            _step_input_events: None,
            step_panel: None,
            step_task: None,
            step_cancelled: None,
            pane: Default::default(),
        });
        let keys = |vcx: &mut gpui::VisualTestContext| {
            view.read_with(vcx, |view, cx| (view.esc_closes_pane(), view.dock_owns_keys(cx)))
        };
        assert_eq!(keys(vcx), (true, false), "Minimal: esc closes the pane; no dock for ⌘J");
        view.update(vcx, |view, cx| view.close_pane(cx));
        assert_eq!(keys(vcx), (false, false), "a closed pane lets esc through");
        view.update(vcx, |view, cx| view.open_pane(cx));
        vcx.update(|_, cx| {
            crate::ui_style::init_with_layout(
                crate::ui_style::UiStyleId::ALL[0],
                layout("compact"),
                cx,
            )
        });
        assert_eq!(keys(vcx), (true, true), "Compact: esc and ⌘J both belong to the pane");
    }

    #[gpui::test]
    fn review_keys_do_not_intercept_the_diff_filter(cx: &mut gpui::TestAppContext) {
        use crate::changes::{
            FileHorizontalState, ParsedDiff, file_list::parse_diff_tree,
            review_state::hunk_identities,
        };
        use std::sync::Arc;
        cx.update(|cx| {
            gpui_base::init(cx);
            cx.set_global(Theme::dark());
            bind_keys(cx, &crate::settings::KeymapConfig::default());
        });
        let (review, _) = fixture();
        let (view, vcx) = cx.add_window_view(|_, cx| {
            let state = cx.new(|_| crate::state::AppState::new());
            let changes = cx.new(|cx| Changes::for_checkout(state, "/repo".into(), cx));
            changes.update(cx, |changes, cx| {
                let patch =
                    "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
                let (files, origins, submodules, layout) = parse_diff_tree(patch, &[]);
                let horizontal = files.iter().map(FileHorizontalState::new).collect();
                changes.scoped = Some(mast_proto::CheckoutDiff {
                    checkout_id: "checkout".into(),
                    device_id: "device".into(),
                    cwd: "/repo".into(),
                    patch: patch.into(),
                    files: Vec::new(),
                    submodules: Vec::new(),
                    additions: 1,
                    deletions: 1,
                    truncated: false,
                    checksum: "sum".into(),
                    updated_at: chrono::Utc::now(),
                });
                changes.scoped_for = Some("local|||/repo|workingTree|||".into());
                changes.parsed = Some(ParsedDiff {
                    key: "checkout:sum:wt".into(),
                    truncated: false,
                    additions: 1,
                    deletions: 1,
                    file_count: 1,
                    horizontal,
                    hunk_identities: Arc::new(hunk_identities(&files)),
                    files: Arc::new(files),
                    origins: Arc::new(origins),
                    submodules: Arc::new(submodules),
                    layout: Arc::new(layout),
                });
                changes.reflatten(cx);
            });
            let mut view = Walkthrough::new(review.into(), changes, cx);
            view.toggle_mode(cx);
            view
        });
        vcx.update(|window, cx| window.draw(cx).clear());
        let filter = view.read_with(vcx, |view, cx| {
            view.changes.as_ref().unwrap().read(cx).file_filter.clone()
        });
        vcx.update(|window, cx| {
            let focus = gpui::Focusable::focus_handle(filter.read(cx), cx);
            window.focus(&focus, cx);
        });
        vcx.simulate_keystrokes("n v t e");
        assert_eq!(
            filter.read_with(vcx, |input, _| input.text().to_owned()),
            "nvte"
        );
        assert!(!view.read_with(vcx, |view, _| view.tour));
    }
}
