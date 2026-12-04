//! The Models section of the item details: one row per launch role with its
//! model, effort and context window, where each value comes from, and one
//! editor per (item, role) that writes only the fields the user changed
//! through `SetRoleModelDefault`.
//!
//! What is shown and what is sent is decided by pure functions and small
//! state structs over a snapshot, so they are tested without a window. A
//! level's current setting is always `layers_for(..)[0].setting`: that layer
//! already folds in the legacy cells, where several of these values live.
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui::{AnyElement, Context, Div, Hsla, SharedString, Stateful, Window, div, prelude::*, px};
use mast_proto::{
    DEFAULT_CLAUDE_MODEL, DEFAULT_WORKER_CONTEXT_WINDOW, ExplicitChoice, FieldPatch, FieldSetting, FieldSource, HarnessId,
    LaunchRole, Model, ModelOptionChoice, ReasoningLevel, ResolvedField, RoleModelSetting, SetRoleModelDefaultParams,
    StandingRoleModel, WORKER_CONTEXT_WINDOW_SIZES, WorkOutlineError, WorkOutlineMutation, default_manager_worker_model,
    layers_for, resolve, resolve_layers,
};

use mast_rpc::model_recommendations::{ModelRecommendationsReply, RecommendationState};

use super::super::actions::{OperationSlot, TRANSPORT_FAILURE_PREFIX, is_transport_failure};
use super::super::store::{WorkItemView, WorkOutlineSnapshot};
use super::{DetailsEvent, SPACE_ROOT_ITEM_ID, WorkItemDetails};
use crate::components::SummaryChip;
use crate::manager_models::{CatalogState, ManagerModels, harness_label, harness_name, harness_of, selectable_harnesses};
use crate::pickers::reasoning_label;
use crate::theme::Theme;

/// Whether Auto can be chosen. It waits for the router.
pub(super) const AUTO_SELECTABLE: bool = false;
/// Whether the Space root offers "Re-fetch pricing" (the `RefetchPricing` RPC).
pub(super) const PRICE_REFETCH_AVAILABLE: bool = true;

/// How long the snapshot may take to show a written value before the row
/// settles for "Saved" with no Undo.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(5);
/// How long the Undo toast, and a "Saved" or refusal note, stay.
const TOAST_LIFETIME: Duration = Duration::from_secs(6);

const AUTO_TEXT: &str = "Auto (router picks)";
const AUTO_UNAVAILABLE: &str = "Available when the router is wired (W4-T5c)";
const UNDO_REFUSED: &str = "Can't undo: this default changed since. The current setting was kept.";
const SAVING: &str = "Saving\u{2026}";
const SAVED: &str = "Saved";

// ---------------------------------------------------------------------------
// Roles, fields and the text of a row
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Model,
    Effort,
    Window,
}

impl Field {
    fn key(self) -> &'static str {
        match self {
            Field::Model => "model",
            Field::Effort => "effort",
            Field::Window => "window",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Field::Model => "Model",
            Field::Effort => "Effort",
            Field::Window => "Context window",
        }
    }
}

/// The roles a scope offers: all of them on the Space root, all but the
/// Assistant (which the host rejects for an item) elsewhere.
fn role_list(space_root: bool) -> Vec<LaunchRole> {
    LaunchRole::ALL
        .into_iter()
        .filter(|role| space_root || *role != LaunchRole::Assistant)
        .collect()
}

fn role_title(role: LaunchRole) -> &'static str {
    match role {
        LaunchRole::Worker => "Worker",
        LaunchRole::Reviewer => "Reviewer",
        LaunchRole::Verifier => "Verifier",
        LaunchRole::Lead => "Lead",
        LaunchRole::Manager => "Manager",
        LaunchRole::Coordinator => "Coordinator",
        LaunchRole::Assistant => "Assistant",
        LaunchRole::Unknown => "Unknown",
    }
}

fn scope_label(item: Option<&WorkItemView>) -> &'static str {
    match item {
        None => "Space",
        Some(item) if item.is_project => "Project",
        Some(_) => "This item",
    }
}

/// "harness, model" (or the harness alone for its own default model).
fn model_text(model: &StandingRoleModel) -> String {
    match &model.model {
        Some(id) => format!("{}, {id}", model.harness),
        None => model.harness.clone(),
    }
}

/// The model a role starts on when nothing sets one; `None` for the
/// Coordinator, which follows its chat.
fn built_in_model(role: LaunchRole) -> Option<StandingRoleModel> {
    match role {
        LaunchRole::Coordinator => None,
        LaunchRole::Lead | LaunchRole::Manager | LaunchRole::Assistant => Some(StandingRoleModel {
            harness: "claude-code".into(),
            model: Some(DEFAULT_CLAUDE_MODEL.into()),
        }),
        _ => Some(default_manager_worker_model()),
    }
}

fn window_label(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens.is_multiple_of(1_000) {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// A window size as a catalog or a person spells it: `272000`, `200k`, `1M`.
fn parse_window(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase();
    if let Some(thousands) = text.strip_suffix('k') {
        return thousands.parse::<u64>().ok().map(|n| n * 1_000);
    }
    if let Some(millions) = text.strip_suffix('m') {
        return millions.parse::<u64>().ok().map(|n| n * 1_000_000);
    }
    text.parse().ok()
}

fn choice_tokens(choice: &ModelOptionChoice) -> Option<u64> {
    parse_window(&choice.id).or_else(|| parse_window(&choice.label))
}

/// What a source reads as, relative to the item being viewed.
fn source_badge(source: &FieldSource, this_item: &str, snapshot: &WorkOutlineSnapshot) -> String {
    match source {
        FieldSource::Item { id } if id == this_item => "This item".into(),
        FieldSource::Item { id } => match snapshot.item(id) {
            Some(item) if !item.title.trim().is_empty() => format!("From {}", item.title.trim()),
            _ => "From a parent item".into(),
        },
        FieldSource::Project { id } if id == this_item => "Project".into(),
        FieldSource::Project { .. } => "From project".into(),
        FieldSource::Space => "Space".into(),
        FieldSource::Auto => "Auto".into(),
        FieldSource::BuiltIn => "Built-in".into(),
        FieldSource::Explicit => "Chosen at launch".into(),
        FieldSource::ExperimentPin => "Experiment pin".into(),
    }
}

fn model_value_text(role: LaunchRole, field: &ResolvedField<StandingRoleModel>) -> String {
    match (&field.value, &field.source) {
        (Some(model), _) => model_text(model),
        (None, FieldSource::Auto) => AUTO_TEXT.into(),
        (None, _) => built_in_model(role).map_or_else(|| "Same as its chat".into(), |model| model_text(&model)),
    }
}

fn effort_value_text(field: &ResolvedField<ReasoningLevel>) -> String {
    match (&field.value, &field.source) {
        (Some(level), _) => reasoning_label(*level).into(),
        (None, FieldSource::Auto) => AUTO_TEXT.into(),
        (None, _) => "Default".into(),
    }
}

fn window_value_text(field: &ResolvedField<u64>) -> String {
    match (&field.value, &field.source) {
        (Some(tokens), _) => window_label(*tokens),
        (None, FieldSource::Auto) => AUTO_TEXT.into(),
        (None, _) => "Default".into(),
    }
}

/// One chip's text and the badge that says where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cell {
    pub(super) text: String,
    pub(super) badge: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleRow {
    model: Cell,
    effort: Cell,
    window: Cell,
    /// The model the role resolves to (its built-in when nothing is set), for
    /// reading the window choices its catalog lists.
    resolved_model: Option<StandingRoleModel>,
}

/// A role's three chips at `item_id` (`""` for the Space root), from the
/// resolver, so the table never re-implements precedence.
fn role_row(snapshot: &WorkOutlineSnapshot, item_id: &str, role: LaunchRole) -> RoleRow {
    let mut resolved = resolve(snapshot, item_id, role, &ExplicitChoice::default());
    resolved.context_window = shown_window(snapshot, role, resolved.context_window);
    let badge = |source: &FieldSource| source_badge(source, item_id, snapshot);
    RoleRow {
        model: Cell { text: model_value_text(role, &resolved.model), badge: badge(&resolved.model.source) },
        effort: Cell { text: effort_value_text(&resolved.effort), badge: badge(&resolved.effort.source) },
        window: Cell {
            text: window_value_text(&resolved.context_window),
            badge: badge(&resolved.context_window.source),
        },
        resolved_model: resolved.model.value.clone().or_else(|| built_in_model(role)),
    }
}

/// The harness whose resolved model is in a loaded catalog and lists no
/// `contextWindow` option, so a window default cannot be set on it.
fn window_unavailable(catalogs: &ManagerModels, target: &Option<String>, model: Option<&StandingRoleModel>) -> Option<HarnessId> {
    let entry = catalog_entry(catalogs, target, model)?;
    let lists_window = entry.options.iter().any(|option| option.id == "contextWindow");
    (!lists_window).then(|| model.and_then(|m| harness_of(&m.harness))).flatten()
}

/// The Worker model chip the project's Manager section shows: the same
/// resolution as the Worker row, with the same badge.
pub(super) fn worker_model_chip(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Cell {
    role_row(snapshot, item_id, LaunchRole::Worker).model
}

/// The Space's Worker window when nobody saved one: the legacy cell always
/// reads a size (its default is [`DEFAULT_WORKER_CONTEXT_WINDOW`]), so a Space
/// where nobody set a window would otherwise read as set there. A saved
/// built-in size is stored in the role's own cell and reads "Space".
fn shown_window(snapshot: &WorkOutlineSnapshot, role: LaunchRole, field: ResolvedField<u64>) -> ResolvedField<u64> {
    let saved = snapshot
        .space_settings
        .role_model_defaults
        .get(LaunchRole::Worker)
        .is_some_and(|setting| matches!(setting.context_window, FieldSetting::Value(_)));
    let built_in = role == LaunchRole::Worker
        && field.source == FieldSource::Space
        && field.value == Some(DEFAULT_WORKER_CONTEXT_WINDOW)
        && !saved;
    if built_in { ResolvedField { source: FieldSource::BuiltIn, ..field } } else { field }
}

/// The next level up, as the text of the Inherit choice. Layer 0 is always
/// the level being edited, so the rest is what clearing the field would give.
fn inherit_label(snapshot: &WorkOutlineSnapshot, item_id: &str, role: LaunchRole, field: Field) -> String {
    let layers = layers_for(snapshot, item_id, role);
    let above = layers.get(1..).unwrap_or(&[]);
    let mut resolved = resolve_layers(above, &ExplicitChoice::default());
    resolved.context_window = shown_window(snapshot, role, resolved.context_window);
    let (text, source) = match field {
        Field::Model => (model_value_text(role, &resolved.model), resolved.model.source),
        Field::Effort => (effort_value_text(&resolved.effort), resolved.effort.source),
        Field::Window => (window_value_text(&resolved.context_window), resolved.context_window.source),
    };
    match source {
        FieldSource::BuiltIn => "Inherit: Built-in".into(),
        FieldSource::Auto => format!("Inherit: {AUTO_TEXT}"),
        other => format!("Inherit: {text} \u{b7} {}", source_badge(&other, item_id, snapshot)),
    }
}

/// The level's current setting: layer 0, which includes the legacy cells.
/// `None` for an item that is not in the snapshot (layer 0 would then be the
/// Space's, which is not what was asked about).
fn current_setting(snapshot: &WorkOutlineSnapshot, item_id: &str, role: LaunchRole) -> Option<RoleModelSetting> {
    if item_id != SPACE_ROOT_ITEM_ID && snapshot.item(item_id).is_none() {
        return None;
    }
    layers_for(snapshot, item_id, role).into_iter().next().map(|layer| layer.setting)
}

fn is_custom(role: LaunchRole, setting: &RoleModelSetting, space_root: bool) -> bool {
    let window = match &setting.context_window {
        FieldSetting::Inherit => false,
        FieldSetting::Auto => true,
        FieldSetting::Value(tokens) => !(space_root && role == LaunchRole::Worker && *tokens == DEFAULT_WORKER_CONTEXT_WINDOW),
    };
    !setting.model.is_inherit() || !setting.effort.is_inherit() || window
}

/// Roles with a setting at this level (the "N custom" chip).
fn count_custom(snapshot: &WorkOutlineSnapshot, item_id: &str, space_root: bool) -> usize {
    role_list(space_root)
        .into_iter()
        .filter(|role| current_setting(snapshot, item_id, *role).is_some_and(|setting| is_custom(*role, &setting, space_root)))
        .count()
}

// ---------------------------------------------------------------------------
// Editing: drafts, touched fields, the patch that is sent
// ---------------------------------------------------------------------------

/// The three choices of an open editor.
#[derive(Debug, Clone, PartialEq)]
struct Draft {
    model: FieldSetting<StandingRoleModel>,
    effort: FieldSetting<ReasoningLevel>,
    window: FieldSetting<u64>,
}

impl Draft {
    fn from_setting(setting: &RoleModelSetting) -> Self {
        Self { model: setting.model.clone(), effort: setting.effort.clone(), window: setting.context_window.clone() }
    }
}

/// What one `SetRoleModelDefault` changes. A field left `None` (or
/// `Unchanged`) stays as the host has it.
#[derive(Debug, Clone, PartialEq)]
struct PatchFields {
    model: Option<FieldSetting<StandingRoleModel>>,
    effort: Option<FieldSetting<ReasoningLevel>>,
    window: Option<FieldSetting<u64>>,
    dismissed: FieldPatch<String>,
}

impl PatchFields {
    /// Only the fields whose draft differs from what the editor opened on.
    fn from_draft(opened: &RoleModelSetting, draft: &Draft) -> Self {
        Self {
            model: (draft.model != opened.model).then(|| draft.model.clone()),
            effort: (draft.effort != opened.effort).then(|| draft.effort.clone()),
            window: (draft.window != opened.context_window).then(|| draft.window.clone()),
            dismissed: FieldPatch::Unchanged,
        }
    }

    fn is_empty(&self) -> bool {
        self.model.is_none() && self.effort.is_none() && self.window.is_none() && self.dismissed.is_unchanged()
    }

    fn to_params(&self, space_id: &str, item: Option<&str>, role: LaunchRole, operation_id: String) -> SetRoleModelDefaultParams {
        SetRoleModelDefaultParams {
            space_id: space_id.to_owned(),
            work_item_id: item.map(str::to_owned),
            role,
            model: self.model.clone(),
            effort: self.effort.clone(),
            context_window: self.window.clone(),
            dismissed: self.dismissed.clone(),
            operation_id,
        }
    }

    /// The serialized request without its operation id: the same text means
    /// the same edit, so a retry keeps its id and a changed draft gets a new one.
    fn inputs(&self, space_id: &str, item: Option<&str>, role: LaunchRole) -> String {
        serde_json::to_string(&self.to_params(space_id, item, role, String::new())).unwrap_or_default()
    }
}

/// A model Value must be one the catalog of its harness lists. Inherit and
/// Auto, and a harness's own default model, need no catalog.
fn validate_model(
    catalogs: &ManagerModels,
    target: &Option<String>,
    model: &FieldSetting<StandingRoleModel>,
) -> Result<(), String> {
    let FieldSetting::Value(value) = model else { return Ok(()) };
    let Some(id) = value.model.as_deref().map(str::trim).filter(|id| !id.is_empty()) else { return Ok(()) };
    let Some(harness) = harness_of(&value.harness) else {
        return Err(format!("{} is not a harness this build knows.", value.harness));
    };
    let label = harness_label(harness);
    match catalogs.state(target, harness) {
        Some(CatalogState::Ready(models)) if models.iter().any(|m| m.id == id) => Ok(()),
        Some(CatalogState::Ready(models)) if models.is_empty() => Err(format!("No {label} models are available on this device.")),
        Some(CatalogState::Ready(_)) => Err(format!("{id} is not a {label} model this device lists.")),
        Some(CatalogState::Failed(error)) => Err(format!("Could not check {id}: the model list failed to load ({error}).")),
        Some(CatalogState::Loading) | None => Err("The model list is still loading.".into()),
    }
}

/// The model whose ladder and window choices apply: the draft's own pick, else
/// what the field would resolve to, else the role's built-in.
fn effective_model(snapshot: &WorkOutlineSnapshot, item_id: &str, role: LaunchRole, draft: &Draft) -> Option<StandingRoleModel> {
    let mut layers = layers_for(snapshot, item_id, role);
    if let Some(first) = layers.first_mut() {
        first.setting.model = draft.model.clone();
    }
    resolve_layers(&layers, &ExplicitChoice::default())
        .model
        .value
        .or_else(|| built_in_model(role))
}

/// The catalog entry of `model`, when its harness's catalog is loaded and lists it.
fn catalog_entry<'a>(catalogs: &'a ManagerModels, target: &Option<String>, model: Option<&StandingRoleModel>) -> Option<&'a Model> {
    let model = model?;
    let id = model.model.as_deref()?;
    let harness = harness_of(&model.harness)?;
    catalogs.models(target, harness)?.iter().find(|m| m.id == id)
}

/// The efforts a model offers: its own ladder, else the harness's.
fn effort_choices(model: Option<&Model>, harness_levels: &[ReasoningLevel]) -> Vec<ReasoningLevel> {
    match model {
        Some(model) if !model.reasoning_levels.is_empty() => model.reasoning_levels.clone(),
        _ => harness_levels.to_vec(),
    }
}

/// The efforts the editor offers for the model the field would resolve to: its
/// catalog ladder, else the ladder its harness advertises (also while the
/// catalog is not loaded). With no resolved model, the harness being viewed.
fn editor_effort_choices(
    catalogs: &ManagerModels,
    harness_levels: &HarnessLevels,
    target: &Option<String>,
    effective: Option<&StandingRoleModel>,
    viewed: HarnessId,
) -> Vec<ReasoningLevel> {
    let harness = effective.and_then(|model| harness_of(&model.harness)).unwrap_or(viewed);
    let fallback = harness_levels.levels(target, harness);
    effort_choices(catalog_entry(catalogs, target, effective), &fallback)
}

/// The sizes the host accepts, narrowed to the ones the model's catalog lists
/// as `contextWindow` choices when it lists any.
fn window_choices(model: Option<&Model>) -> Vec<u64> {
    let listed: Vec<u64> = model
        .and_then(|model| model.options.iter().find(|option| option.id == "contextWindow"))
        .map(|option| option.choices.iter().filter_map(choice_tokens).collect())
        .unwrap_or_default();
    WORKER_CONTEXT_WINDOW_SIZES
        .into_iter()
        .filter(|size| listed.is_empty() || listed.contains(size))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModeChoice {
    key: &'static str,
    label: String,
    selected: bool,
    enabled: bool,
}

/// Inherit and Auto for one field. A value is chosen from the field's own list.
fn mode_choices<T>(current: &FieldSetting<T>, inherit_label: String, auto_selectable: bool) -> [ModeChoice; 2] {
    [
        ModeChoice { key: "inherit", label: inherit_label, selected: current.is_inherit(), enabled: true },
        ModeChoice { key: "auto", label: "Auto".into(), selected: matches!(current, FieldSetting::Auto), enabled: auto_selectable },
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Editability {
    Editable,
    Archived,
    Unsupported,
}

fn editability(archived: bool, supported: bool) -> Editability {
    if archived {
        Editability::Archived
    } else if !supported {
        Editability::Unsupported
    } else {
        Editability::Editable
    }
}

impl Editability {
    fn note(self) -> Option<&'static str> {
        match self {
            Editability::Editable => None,
            Editability::Archived => Some("This item is archived, so its model defaults are read-only."),
            Editability::Unsupported => Some("This Space's host cannot store model defaults yet, so the table is read-only."),
        }
    }
}

// ---------------------------------------------------------------------------
// Undo: what a suggestion changed, and the toast that offers to take it back
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Change<T> {
    before: T,
    after: T,
}

/// For each field an Accept or Dismiss touched, what it was and what was written.
#[derive(Debug, Clone, PartialEq)]
struct Delta {
    model: Option<Change<FieldSetting<StandingRoleModel>>>,
    effort: Option<Change<FieldSetting<ReasoningLevel>>>,
    window: Option<Change<FieldSetting<u64>>>,
    dismissed: Option<Change<Option<String>>>,
}

impl Delta {
    /// `before` is read from the level's current setting, `after` is what `patch` writes.
    fn capture(current: &RoleModelSetting, patch: &PatchFields) -> Self {
        fn change<T: Clone>(before: &FieldSetting<T>, after: &FieldSetting<T>) -> Change<FieldSetting<T>> {
            Change { before: before.clone(), after: after.clone() }
        }
        Self {
            model: patch.model.as_ref().map(|after| change(&current.model, after)),
            effort: patch.effort.as_ref().map(|after| change(&current.effort, after)),
            window: patch.window.as_ref().map(|after| change(&current.context_window, after)),
            dismissed: match &patch.dismissed {
                FieldPatch::Unchanged => None,
                FieldPatch::Clear => Some(Change { before: current.dismissed.clone(), after: None }),
                FieldPatch::Set(fingerprint) => Some(Change { before: current.dismissed.clone(), after: Some(fingerprint.clone()) }),
            },
        }
    }

    /// Whether the write would change nothing.
    fn is_noop(&self) -> bool {
        self.model.as_ref().is_none_or(|c| c.before == c.after)
            && self.effort.as_ref().is_none_or(|c| c.before == c.after)
            && self.window.as_ref().is_none_or(|c| c.before == c.after)
            && self.dismissed.as_ref().is_none_or(|c| c.before == c.after)
    }

    /// Every touched field of `current` still reads what was written.
    fn applied(&self, current: &RoleModelSetting) -> bool {
        self.model.as_ref().is_none_or(|c| current.model == c.after)
            && self.effort.as_ref().is_none_or(|c| current.effort == c.after)
            && self.window.as_ref().is_none_or(|c| current.context_window == c.after)
            && self.dismissed.as_ref().is_none_or(|c| current.dismissed == c.after)
    }

    /// The write that puts every touched field back as it was.
    fn restore(&self) -> PatchFields {
        PatchFields {
            model: self.model.as_ref().map(|c| c.before.clone()),
            effort: self.effort.as_ref().map(|c| c.before.clone()),
            window: self.window.as_ref().map(|c| c.before.clone()),
            dismissed: match &self.dismissed {
                None => FieldPatch::Unchanged,
                Some(Change { before: None, .. }) => FieldPatch::Clear,
                Some(Change { before: Some(fingerprint), .. }) => FieldPatch::Set(fingerprint.clone()),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct UndoRecord {
    text: &'static str,
    delta: Delta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OfferState {
    Ready,
    Sent,
    Failed,
}

/// Where one role's Accept or Dismiss stands after the host replied.
#[derive(Debug, Clone, PartialEq)]
enum UndoFlow {
    /// The reply came; the snapshot does not show the written value yet.
    Waiting { record: UndoRecord, seq: u64 },
    /// The snapshot shows it: the toast is up.
    Offered { record: UndoRecord, seq: u64, state: OfferState },
    /// The snapshot never showed it: no Undo.
    Saved { seq: u64 },
    /// A line in the toast's place, such as the refusal.
    Notice { text: String, seq: u64 },
}

#[derive(Debug, Clone, PartialEq)]
enum UndoClick {
    Ignored,
    Refused { seq: u64 },
    Send(PatchFields),
}

#[derive(Debug, Default)]
struct UndoFlows {
    by_role: HashMap<LaunchRole, UndoFlow>,
    seq: u64,
}

impl UndoFlows {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// The host accepted the write. Returns the id of the bounded wait.
    fn reply_ok(&mut self, role: LaunchRole, record: UndoRecord) -> u64 {
        let seq = self.next_seq();
        self.by_role.insert(role, UndoFlow::Waiting { record, seq });
        seq
    }

    fn waiting_roles(&self) -> Vec<LaunchRole> {
        self.by_role
            .iter()
            .filter(|(_, flow)| matches!(flow, UndoFlow::Waiting { .. }))
            .map(|(role, _)| *role)
            .collect()
    }

    fn drop_toasts(&mut self) {
        self.by_role
            .retain(|_, flow| !matches!(flow, UndoFlow::Offered { .. } | UndoFlow::Notice { .. }));
    }

    /// The snapshot as it is now. Raises the toast when it shows what was
    /// written; returns the id of the toast's lifetime.
    fn observe(&mut self, role: LaunchRole, current: Option<&RoleModelSetting>) -> Option<u64> {
        let shown = match self.by_role.get(&role) {
            Some(UndoFlow::Waiting { record, .. }) => current.is_some_and(|current| record.delta.applied(current)),
            _ => return None,
        };
        if !shown {
            return None;
        }
        let Some(UndoFlow::Waiting { record, .. }) = self.by_role.remove(&role) else { return None };
        self.drop_toasts();
        let seq = self.next_seq();
        self.by_role.insert(role, UndoFlow::Offered { record, seq, state: OfferState::Ready });
        Some(seq)
    }

    /// The bounded wait ran out: the row reads "Saved" with no Undo. Returns
    /// the id of that note's lifetime.
    fn wait_expired(&mut self, seq: u64) -> Option<u64> {
        let role = self
            .by_role
            .iter()
            .find_map(|(role, flow)| matches!(flow, UndoFlow::Waiting { seq: s, .. } if *s == seq).then_some(*role))?;
        let next = self.next_seq();
        self.by_role.insert(role, UndoFlow::Saved { seq: next });
        Some(next)
    }

    /// The toast's, note's or refusal's lifetime ran out.
    fn expire(&mut self, seq: u64) -> bool {
        let before = self.by_role.len();
        self.by_role.retain(|_, flow| match flow {
            UndoFlow::Offered { seq: s, .. } | UndoFlow::Notice { seq: s, .. } | UndoFlow::Saved { seq: s } => *s != seq,
            UndoFlow::Waiting { .. } => true,
        });
        self.by_role.len() != before
    }

    /// The toast's own close button.
    fn dismiss(&mut self, role: LaunchRole) {
        if matches!(self.by_role.get(&role), Some(UndoFlow::Offered { .. } | UndoFlow::Notice { .. })) {
            self.by_role.remove(&role);
        }
    }

    /// Undo was clicked. It re-reads `current`: when every touched field still
    /// reads what was written it sends the restoring write, otherwise nothing.
    fn click_undo(&mut self, role: LaunchRole, current: Option<&RoleModelSetting>) -> UndoClick {
        let (applied, patch) = match self.by_role.get_mut(&role) {
            Some(UndoFlow::Offered { record, state, .. }) if *state != OfferState::Sent => {
                let applied = current.is_some_and(|current| record.delta.applied(current));
                if applied {
                    *state = OfferState::Sent;
                }
                (applied, record.delta.restore())
            }
            _ => return UndoClick::Ignored,
        };
        if applied {
            return UndoClick::Send(patch);
        }
        let seq = self.next_seq();
        self.by_role.insert(role, UndoFlow::Notice { text: UNDO_REFUSED.into(), seq });
        UndoClick::Refused { seq }
    }

    fn undo_done(&mut self, role: LaunchRole) {
        self.by_role.remove(&role);
    }

    /// The restoring write failed. A transport failure leaves the toast able to
    /// retry with the same operation id; anything else replaces it with the
    /// host's message (returning that note's lifetime id).
    fn undo_failed(&mut self, role: LaunchRole, transport: bool, message: String) -> Option<u64> {
        if transport {
            if let Some(UndoFlow::Offered { state, .. }) = self.by_role.get_mut(&role) {
                *state = OfferState::Failed;
            }
            return None;
        }
        let seq = self.next_seq();
        self.by_role.insert(role, UndoFlow::Notice { text: message, seq });
        Some(seq)
    }

    fn toast(&self) -> Option<(LaunchRole, &UndoFlow)> {
        self.by_role
            .iter()
            .find(|(_, flow)| matches!(flow, UndoFlow::Offered { .. } | UndoFlow::Notice { .. }))
            .map(|(role, flow)| (*role, flow))
    }

    /// The row's note while the snapshot catches up or after it never did.
    fn note(&self, role: LaunchRole) -> Option<&'static str> {
        match self.by_role.get(&role) {
            Some(UndoFlow::Waiting { .. }) => Some(SAVING),
            Some(UndoFlow::Saved { .. }) => Some(SAVED),
            _ => None,
        }
    }

    fn clear(&mut self) {
        self.by_role.clear();
    }
}

// ---------------------------------------------------------------------------
// Operations: one id per logical edit, one write in flight per (item, role)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Save,
    Accept,
    Dismiss,
    Undo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    Definitive,
    Transport,
}

impl Outcome {
    fn of(error: &WorkOutlineError) -> Self {
        if is_transport_failure(error) { Outcome::Transport } else { Outcome::Definitive }
    }
}

/// One (item, role)'s pending record. Save, Accept and Dismiss share a slot
/// (their inputs differ, so their ids do); Undo has its own.
#[derive(Debug, Default)]
struct RoleOp {
    slot: OperationSlot,
    undo_slot: OperationSlot,
    in_flight: Option<OpKind>,
    transport_failed: bool,
}

impl RoleOp {
    /// The operation id to send `inputs` with, or `None` while another write
    /// for this (item, role) is in flight.
    fn begin(&mut self, kind: OpKind, inputs: &str) -> Option<String> {
        if self.in_flight.is_some() {
            return None;
        }
        self.in_flight = Some(kind);
        self.transport_failed = false;
        let slot = if kind == OpKind::Undo { &mut self.undo_slot } else { &mut self.slot };
        Some(slot.id_for(inputs))
    }

    /// The slot resets on success and on a definitive error, so the next edit
    /// gets a new id; a transport failure keeps it for the retry.
    fn finish(&mut self, kind: OpKind, outcome: Outcome) {
        self.in_flight = None;
        let slot = if kind == OpKind::Undo { &mut self.undo_slot } else { &mut self.slot };
        match outcome {
            Outcome::Done | Outcome::Definitive => *slot = OperationSlot::default(),
            Outcome::Transport => self.transport_failed = true,
        }
    }
}

// ---------------------------------------------------------------------------
// Suggestions and prices: stubs until the recommendation engine and the price
// fetch exist
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct SuggestionScope {
    space_id: String,
    item_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Suggestion {
    model: Option<StandingRoleModel>,
    effort: Option<ReasoningLevel>,
    window: Option<u64>,
    fingerprint: String,
    why: String,
    /// Built from every project's runs, because this project had too few.
    from_all_projects: bool,
}

impl Suggestion {
    /// Accepting writes every field the suggestion names.
    fn patch(&self) -> PatchFields {
        PatchFields {
            model: self.model.clone().map(FieldSetting::Value),
            effort: self.effort.map(FieldSetting::Value),
            window: self.window.map(FieldSetting::Value),
            dismissed: FieldPatch::Unchanged,
        }
    }

    fn text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.extend(self.model.as_ref().map(model_text));
        parts.extend(self.effort.map(|level| reasoning_label(level).to_owned()));
        parts.extend(self.window.map(window_label));
        let text = parts.join(" \u{b7} ");
        if self.from_all_projects { format!("{text} (from all projects)") } else { text }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum SuggestionState {
    Collecting { have: u32, need: u32 },
    None,
    Suggested(Suggestion),
}

trait SuggestionSource {
    fn suggestion(&self, scope: &SuggestionScope, role: LaunchRole) -> SuggestionState;
}

/// Runs a role needs before the engine suggests anything; shown until a reply arrives.
const COLLECTING_NEED: u32 = 5;

/// The production source before a reply arrives, and for a scope it has no
/// reply for: nothing to suggest yet.
struct CollectingSuggestions;

impl SuggestionSource for CollectingSuggestions {
    fn suggestion(&self, _scope: &SuggestionScope, _role: LaunchRole) -> SuggestionState {
        SuggestionState::Collecting { have: 0, need: COLLECTING_NEED }
    }
}

/// The engine's last reply for one scope.
struct EngineSuggestions {
    scope: SuggestionScope,
    reply: ModelRecommendationsReply,
}

impl SuggestionSource for EngineSuggestions {
    fn suggestion(&self, scope: &SuggestionScope, role: LaunchRole) -> SuggestionState {
        if *scope != self.scope {
            return SuggestionState::Collecting { have: 0, need: COLLECTING_NEED };
        }
        let Some(found) = self.reply.recommendations.iter().find(|found| found.role == role) else {
            return SuggestionState::None;
        };
        match &found.state {
            RecommendationState::Collecting { have, need } => SuggestionState::Collecting { have: *have, need: *need },
            RecommendationState::Suggested { model, effort, window, fingerprint, why, .. } => {
                SuggestionState::Suggested(Suggestion {
                    model: model.clone(),
                    effort: *effort,
                    window: *window,
                    fingerprint: fingerprint.clone(),
                    why: why.clone(),
                    from_all_projects: found.from_all_projects,
                })
            }
            RecommendationState::None | RecommendationState::Unknown => SuggestionState::None,
        }
    }
}

/// The recommendation request in flight or answered for one (scope, device).
#[derive(Default)]
struct RecommendationFetch {
    requested_for: Option<(SuggestionScope, Option<String>)>,
    /// Bumped per request so a late reply for an old scope is dropped.
    generation: u64,
}

/// A dismissed suggestion stays hidden until its fingerprint changes.
fn suggestion_visible(dismissed: Option<&str>, suggestion: &Suggestion) -> bool {
    dismissed != Some(suggestion.fingerprint.as_str())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PriceState {
    NotSynced,
    Synced { date: String },
}

trait PriceLookup {
    fn state(&self) -> PriceState;
    fn has_price(&self, harness: &str, model: &str) -> bool;
}

/// The production lookup until prices are fetched.
struct NoPrices;

impl PriceLookup for NoPrices {
    fn state(&self) -> PriceState {
        PriceState::NotSynced
    }

    fn has_price(&self, _harness: &str, _model: &str) -> bool {
        false
    }
}

fn price_chip(state: &PriceState) -> SummaryChip {
    let label = match state {
        PriceState::NotSynced => "Prices: not synced".to_owned(),
        PriceState::Synced { date } => format!("Prices synced {date}"),
    };
    SummaryChip::neutral(label).with_selector("models-prices-chip")
}

/// Only a synced table can say a model has no price.
fn shows_no_price(prices: &dyn PriceLookup, harness: &str, model: &str) -> bool {
    matches!(prices.state(), PriceState::Synced { .. }) && !prices.has_price(harness, model)
}

fn refetch_visible(available: bool, space_root: bool) -> bool {
    available && space_root
}

// ---------------------------------------------------------------------------
// State of the section
// ---------------------------------------------------------------------------

/// The open editor of one role.
#[derive(Debug, Clone, PartialEq)]
struct Editor {
    role: LaunchRole,
    focus: Field,
    /// The level's setting when the editor opened: "touched" is measured against it.
    opened: RoleModelSetting,
    draft: Draft,
    /// The harness whose models the list shows.
    harness: HarnessId,
    error: Option<String>,
}

/// What a device's harness list currently holds.
#[derive(Debug, Clone, PartialEq)]
enum HarnessLevelsState {
    Loading,
    Ready(Vec<(HarnessId, Vec<ReasoningLevel>)>),
    Failed,
}

/// The reasoning ladder each harness advertises, per device. A model whose
/// catalog row lists no ladder of its own offers its harness's, as the
/// pickers' traits popover does. A failed load is kept, not retried on every
/// draw; Reload and Retry load again.
#[derive(Debug, Default)]
struct HarnessLevels {
    loads: HashMap<Option<String>, HarnessLevelsState>,
}

impl HarnessLevels {
    /// Whether the caller should start a load for `target` now.
    fn begin(&mut self, target: &Option<String>, force: bool) -> bool {
        match self.loads.get(target) {
            Some(HarnessLevelsState::Loading) => return false,
            Some(_) if !force => return false,
            _ => {}
        }
        self.loads.insert(target.clone(), HarnessLevelsState::Loading);
        true
    }

    fn finish(&mut self, target: &Option<String>, result: Result<Vec<(HarnessId, Vec<ReasoningLevel>)>, String>) {
        let state = match result {
            Ok(levels) => HarnessLevelsState::Ready(levels),
            Err(_) => HarnessLevelsState::Failed,
        };
        self.loads.insert(target.clone(), state);
    }

    /// The ladder `harness` advertises on `target`; empty until the list loads.
    fn levels(&self, target: &Option<String>, harness: HarnessId) -> Vec<ReasoningLevel> {
        match self.loads.get(target) {
            Some(HarnessLevelsState::Ready(list)) => {
                list.iter().find(|(id, _)| *id == harness).map(|(_, levels)| levels.clone()).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }
}

pub(super) struct ModelsState {
    /// The item this state was last used for.
    scope: Option<String>,
    editor: Option<Editor>,
    catalogs: ManagerModels,
    harness_levels: HarnessLevels,
    ops: HashMap<(String, LaunchRole), RoleOp>,
    flows: UndoFlows,
    why_open: HashSet<LaunchRole>,
    /// A definitive host error, shown as one line under the section.
    error: Option<String>,
    suggestions: Box<dyn SuggestionSource>,
    recommendations: RecommendationFetch,
    prices: Box<dyn PriceLookup>,
}

impl Default for ModelsState {
    fn default() -> Self {
        Self {
            scope: None,
            editor: None,
            catalogs: ManagerModels::default(),
            harness_levels: HarnessLevels::default(),
            ops: HashMap::new(),
            flows: UndoFlows::default(),
            why_open: HashSet::new(),
            error: None,
            suggestions: Box::new(CollectingSuggestions),
            recommendations: RecommendationFetch::default(),
            prices: Box::new(NoPrices),
        }
    }
}

impl ModelsState {
    pub(super) fn collapse(&mut self) {
        self.why_open.clear();
    }

    /// Another item closes the editor, drops its draft and the toast.
    fn sync_scope(&mut self, item_id: &str) {
        if self.scope.as_deref() == Some(item_id) {
            return;
        }
        self.scope = Some(item_id.to_owned());
        self.editor = None;
        self.flows.clear();
        self.why_open.clear();
        self.error = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tick {
    WaitExpired,
    Expire,
}

// ---------------------------------------------------------------------------
// Elements
// ---------------------------------------------------------------------------

fn chip_button(id: String, label: impl Into<SharedString>, selected: bool, enabled: bool, theme: &Theme) -> Stateful<Div> {
    let selector = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector.clone())
        .px(px(8.0))
        .py(px(3.0))
        .border_1()
        .border_color(if selected { theme.accent } else { theme.border })
        .text_size(crate::typography::ui_rems(11.0))
        .text_color(if enabled { theme.text } else { theme.text_faint })
        .when(enabled, |el| el.cursor_pointer())
        .child(label.into())
}

fn small_button(id: String, label: &'static str, theme: &Theme) -> Stateful<Div> {
    let selector = id.clone();
    crate::components::outline_small_button(SharedString::from(id), label, theme).debug_selector(move || selector.clone())
}

fn note_line(text: impl Into<String>, selector: impl Into<String>, color: Hsla, theme: &Theme) -> Div {
    let selector = selector.into();
    crate::components::outline_execution_line(text.into(), 11.0, color, theme).debug_selector(move || selector.clone())
}

impl WorkItemDetails {
    /// The device that lists the Space's models and stores its defaults.
    fn models_target(&self, cx: &Context<Self>) -> Option<String> {
        self.state.read(cx).space_row(&self.space_id).map(|space| space.device_id.clone())
    }

    fn models_supported(&self, cx: &Context<Self>) -> bool {
        self.models_target(cx).is_some_and(|device| {
            self.state
                .read(cx)
                .device_supports(&device, mast_proto::capabilities::ROLE_MODEL_DEFAULTS_V1)
        })
    }

    fn models_editability(&self, cx: &Context<Self>) -> Editability {
        let archived = self.item().is_some_and(|item| item.archived_at.is_some());
        editability(archived, self.models_supported(cx))
    }

    /// Ask the engine that owns the Space for suggestions, once per (scope,
    /// device). A failed reply, including `unknown method` from an older peer,
    /// keeps what is shown and is not retried until the scope changes.
    fn ensure_recommendations(&mut self, cx: &mut Context<Self>) {
        let scope = self.models_scope();
        let target = self.state.read(cx).space_row(&self.space_id).map(|space| space.device_id.clone());
        let wanted = (scope.clone(), target.clone());
        if self.models.recommendations.requested_for.as_ref() == Some(&wanted) {
            return;
        }
        self.models.recommendations.requested_for = Some(wanted);
        self.models.recommendations.generation += 1;
        let generation = self.models.recommendations.generation;
        let task = self.state.read(cx).work_outline_actions().model_recommendations(
            &scope.space_id,
            scope.item_id.as_deref(),
            target,
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.models.recommendations.generation != generation {
                    return;
                }
                if let Ok(reply) = result {
                    this.models.suggestions = Box::new(EngineSuggestions { scope, reply });
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn models_scope(&self) -> SuggestionScope {
        SuggestionScope {
            space_id: self.space_id.clone(),
            item_id: (!self.is_space_root()).then(|| self.item_id.clone()),
        }
    }

    fn models_view_key(&self, role: LaunchRole) -> String {
        format!("{}:{}", self.item_id, role.as_str())
    }

    /// Escape closes an open editor and discards its draft. Returns whether
    /// there was one, so the panel's own Escape handling runs only without it.
    pub(super) fn models_escape(&mut self) -> bool {
        self.models.editor.take().is_some()
    }

    fn close_models_editor(&mut self, cx: &mut Context<Self>) {
        if self.models.editor.take().is_some() {
            cx.notify();
        }
    }

    fn models_busy(&self, role: LaunchRole) -> bool {
        self.models
            .ops
            .get(&(self.item_id.clone(), role))
            .is_some_and(|op| op.in_flight.is_some())
    }

    fn arm_models_timer(&mut self, seq: u64, tick: Tick, cx: &mut Context<Self>) {
        let after = match tick {
            Tick::WaitExpired => SNAPSHOT_WAIT,
            Tick::Expire => TOAST_LIFETIME,
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            this.update(cx, |this, cx| {
                match tick {
                    Tick::WaitExpired => {
                        if let Some(next) = this.models.flows.wait_expired(seq) {
                            this.arm_models_timer(next, Tick::Expire, cx);
                        }
                    }
                    Tick::Expire => {
                        this.models.flows.expire(seq);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Lets a role whose reply came check the snapshot; raises its toast when
    /// the snapshot shows what was written.
    fn models_sync_flows(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else { return };
        for role in self.models.flows.waiting_roles() {
            let current = current_setting(&snapshot, &self.item_id, role);
            if let Some(seq) = self.models.flows.observe(role, current.as_ref()) {
                self.arm_models_timer(seq, Tick::Expire, cx);
            }
        }
    }

    /// Start (or reuse) the catalog load for `harness` on the Space's device.
    /// `reload` forces it, as the Reload and Retry controls do.
    fn load_models_catalog(&mut self, harness: HarnessId, reload: bool, cx: &mut Context<Self>) {
        let target = self.models_target(cx);
        self.load_harness_levels(&target, reload, cx);
        let started = if reload {
            self.models.catalogs.begin_reload(&target, harness)
        } else {
            self.models.catalogs.begin_load(&target, harness, false, Instant::now())
        };
        if !started {
            return;
        }
        let task = self.state.read(cx).work_outline_actions().list_models(harness, target.clone(), reload);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // The same rows the pickers show: no literal `default` row, and
                // a `[1m]` variant folds into its base model.
                let result = result
                    .map(|models| crate::pickers::normalize_model_rows(harness, models))
                    .map_err(|error| error.message);
                this.models.catalogs.finish(&target, harness, result, Instant::now());
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Start (or reuse) the load of the harness descriptors on `target`: their
    /// ladders are the effort choices of a model whose catalog row lists none.
    fn load_harness_levels(&mut self, target: &Option<String>, force: bool, cx: &mut Context<Self>) {
        if !self.models.harness_levels.begin(target, force) {
            return;
        }
        let task = self.state.read(cx).work_outline_actions().list_harnesses(target.clone());
        let target = target.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await.map_err(|error| error.message).map(|descriptors| {
                descriptors
                    .into_iter()
                    .map(|descriptor| (descriptor.id, descriptor.reasoning_levels))
                    .collect::<Vec<_>>()
            });
            this.update(cx, |this, cx| {
                this.models.harness_levels.finish(&target, result);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_models_editor(&mut self, role: LaunchRole, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        if self.models_editability(cx) != Editability::Editable {
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else { return };
        window.focus(&self.focus, cx);
        if let Some(editor) = self.models.editor.as_mut().filter(|editor| editor.role == role) {
            editor.focus = field;
            cx.notify();
            return;
        }
        let opened = current_setting(&snapshot, &self.item_id, role).unwrap_or_default();
        let draft = Draft::from_setting(&opened);
        let effective = effective_model(&snapshot, &self.item_id, role, &draft);
        let harness = self.models.catalogs.viewed(&self.models_view_key(role), effective.as_ref());
        self.models.error = None;
        // A failure of an earlier save is about those inputs, not this editor's.
        if let Some(op) = self.models.ops.get_mut(&(self.item_id.clone(), role)) {
            op.transport_failed = false;
        }
        self.models.editor = Some(Editor { role, focus: field, opened, draft, harness, error: None });
        self.load_models_catalog(harness, false, cx);
        cx.notify();
    }

    fn edit_models_draft(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Draft)) {
        if let Some(editor) = &mut self.models.editor {
            change(&mut editor.draft);
            editor.error = None;
        }
        cx.notify();
    }

    fn set_models_mode(&mut self, field: Field, auto: bool, cx: &mut Context<Self>) {
        self.edit_models_draft(cx, |draft| match field {
            Field::Model => draft.model = if auto { FieldSetting::Auto } else { FieldSetting::Inherit },
            Field::Effort => draft.effort = if auto { FieldSetting::Auto } else { FieldSetting::Inherit },
            Field::Window => draft.window = if auto { FieldSetting::Auto } else { FieldSetting::Inherit },
        });
    }

    fn switch_models_harness(&mut self, harness: HarnessId, cx: &mut Context<Self>) {
        let Some(role) = self.models.editor.as_ref().map(|editor| editor.role) else { return };
        let key = self.models_view_key(role);
        if let Some(editor) = self.models.editor.as_mut() {
            editor.harness = harness;
        }
        self.models.catalogs.view(&key, harness);
        self.load_models_catalog(harness, false, cx);
        cx.notify();
    }

    /// Save: one mutation with only the touched fields, or nothing when none
    /// was touched.
    pub(super) fn save_models_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.models.editor.clone() else { return };
        let role = editor.role;
        if self.models_busy(role) {
            return;
        }
        let patch = PatchFields::from_draft(&editor.opened, &editor.draft);
        if patch.is_empty() {
            self.models.editor = None;
            cx.notify();
            return;
        }
        let target = self.models_target(cx);
        if let Some(model) = &patch.model
            && let Err(reason) = validate_model(&self.models.catalogs, &target, model)
        {
            if let Some(editor) = self.models.editor.as_mut() {
                editor.error = Some(reason);
            }
            cx.notify();
            return;
        }
        self.send_models_write(role, OpKind::Save, patch, "", cx);
    }

    pub(super) fn accept_models_suggestion(&mut self, role: LaunchRole, cx: &mut Context<Self>) {
        let SuggestionState::Suggested(suggestion) = self.models.suggestions.suggestion(&self.models_scope(), role) else {
            return;
        };
        self.send_models_write(role, OpKind::Accept, suggestion.patch(), "Accepted the suggested default", cx);
    }

    pub(super) fn dismiss_models_suggestion(&mut self, role: LaunchRole, cx: &mut Context<Self>) {
        let SuggestionState::Suggested(suggestion) = self.models.suggestions.suggestion(&self.models_scope(), role) else {
            return;
        };
        let patch = PatchFields {
            model: None,
            effort: None,
            window: None,
            dismissed: FieldPatch::Set(suggestion.fingerprint),
        };
        self.send_models_write(role, OpKind::Dismiss, patch, "Dismissed the suggestion", cx);
    }

    pub(super) fn undo_models_change(&mut self, role: LaunchRole, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else { return };
        if self.models_busy(role) {
            return;
        }
        let current = current_setting(&snapshot, &self.item_id, role);
        match self.models.flows.click_undo(role, current.as_ref()) {
            UndoClick::Ignored => {}
            UndoClick::Refused { seq } => self.arm_models_timer(seq, Tick::Expire, cx),
            UndoClick::Send(patch) => self.send_models_write(role, OpKind::Undo, patch, "", cx),
        }
        cx.notify();
    }

    /// Send one `SetRoleModelDefault` for (this item, `role`). A second write
    /// for the same (item, role) while one is in flight is ignored.
    fn send_models_write(&mut self, role: LaunchRole, kind: OpKind, patch: PatchFields, text: &'static str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else { return };
        let item_id = self.item_id.clone();
        let scope_item = (!self.is_space_root()).then(|| item_id.clone());
        let record = if matches!(kind, OpKind::Accept | OpKind::Dismiss) {
            let Some(current) = current_setting(&snapshot, &item_id, role) else { return };
            let delta = Delta::capture(&current, &patch);
            if delta.is_noop() {
                return;
            }
            Some(UndoRecord { text, delta })
        } else {
            None
        };
        let inputs = patch.inputs(&self.space_id, scope_item.as_deref(), role);
        let Some(operation_id) = self.models.ops.entry((item_id, role)).or_default().begin(kind, &inputs) else {
            return;
        };
        self.models.error = None;
        let params = patch.to_params(&self.space_id, scope_item.as_deref(), role, operation_id);
        let task = self
            .state
            .read(cx)
            .work_outline_actions()
            .mutate(WorkOutlineMutation::SetRoleModelDefault(params));
        cx.spawn(async move |this, cx| {
            let result = task.await.map(|_| ());
            this.update(cx, |this, cx| this.models_reply(role, kind, record, result, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    fn models_reply(
        &mut self,
        role: LaunchRole,
        kind: OpKind,
        record: Option<UndoRecord>,
        result: Result<(), WorkOutlineError>,
        cx: &mut Context<Self>,
    ) {
        let outcome = match &result {
            Ok(()) => Outcome::Done,
            Err(error) => Outcome::of(error),
        };
        if let Some(op) = self.models.ops.get_mut(&(self.item_id.clone(), role)) {
            op.finish(kind, outcome);
        }
        // A setting changed, so what the engine suggests against it may have too;
        // the next render asks again.
        if result.is_ok() {
            self.models.recommendations.requested_for = None;
        }
        match (result, kind) {
            (Ok(()), OpKind::Save) => {
                if self.models.editor.as_ref().is_some_and(|editor| editor.role == role) {
                    self.models.editor = None;
                }
            }
            (Ok(()), OpKind::Accept | OpKind::Dismiss) => {
                if let Some(record) = record {
                    let seq = self.models.flows.reply_ok(role, record);
                    self.arm_models_timer(seq, Tick::WaitExpired, cx);
                    self.models_sync_flows(cx);
                }
            }
            (Ok(()), OpKind::Undo) => self.models.flows.undo_done(role),
            (Err(error), OpKind::Undo) => {
                if let Some(seq) = self.models.flows.undo_failed(role, outcome == Outcome::Transport, error.message) {
                    self.arm_models_timer(seq, Tick::Expire, cx);
                }
            }
            // The editor shows "Couldn't reach the host" with a Retry that
            // re-sends the same change under the same operation id.
            (Err(_), OpKind::Save) if outcome == Outcome::Transport => {}
            (Err(error), _) => self.models.error = Some(error.message),
        }
        cx.notify();
    }

    // ---- rendering ----

    /// The Models section for the Space root (`item` is `None`), a project or
    /// an item.
    pub(super) fn render_models_section(
        &mut self,
        item: Option<&WorkItemView>,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if item.is_none() && !self.is_space_root() {
            return None;
        }
        let item_id = self.item_id.clone();
        self.models.sync_scope(&item_id);
        self.models_sync_flows(cx);
        self.ensure_pricing_status(cx);
        self.ensure_recommendations(cx);
        let space_root = item.is_none();
        let price_state = match self.price_sync_date() {
            Some(date) => PriceState::Synced { date },
            None => PriceState::NotSynced,
        };
        let summary = vec![
            super::super::section_summaries::models_custom_chip(count_custom(snapshot, &item_id, space_root)),
            price_chip(&price_state),
        ];
        Some(self.section("models", "Models", summary, false, theme, cx, |this, cx| {
            this.render_models_body(item, snapshot, theme, cx)
        }))
    }

    fn render_models_body(&mut self, item: Option<&WorkItemView>, snapshot: &WorkOutlineSnapshot, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let space_root = item.is_none();
        let editability = self.models_editability(cx);
        let editable = editability == Editability::Editable;
        let scope = self.models_scope();
        let mut body = crate::components::outline_section("models-section", theme);
        if let Some(note) = editability.note() {
            body = body.child(note_line(note, "models-readonly-note", theme.text_faint, theme));
        }
        body = body.child(self.render_prices_row(space_root, theme, cx));
        let open_editor = self.models.editor.clone();
        for role in role_list(space_root) {
            let row = role_row(snapshot, &self.item_id, role);
            let current = current_setting(snapshot, &self.item_id, role).unwrap_or_default();
            let mut block = div().flex().flex_col().gap(px(6.0));
            block = block.child(self.render_role_row(role, &row, &current, editable, &scope, theme, cx));
            if let Some(editor) = open_editor.as_ref().filter(|editor| editor.role == role) {
                let card = self.render_models_editor(editor, item, snapshot, theme, cx);
                // On release, not press: closing the card on press moves the rows
                // below it up before the release, so the click that was aimed at
                // another role's chip would land on something else.
                block = block
                    .on_mouse_up_out(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| this.close_models_editor(cx)))
                    .child(card);
            }
            body = body.child(block);
        }
        if let Some(toast) = self.render_models_toast(theme, cx) {
            body = body.child(toast);
        }
        if let Some(error) = self.models.error.clone() {
            body = body.child(note_line(error, "models-error", theme.warning, theme));
        }
        body.child(note_line(
            "Used by new chats started without a model, effort or context window. Running chats keep theirs.",
            "models-note",
            theme.text_faint,
            theme,
        ))
        .into_any_element()
    }

    fn render_prices_row(&self, space_root: bool, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mut row = crate::components::outline_detail_row(theme).flex_wrap();
        if refetch_visible(PRICE_REFETCH_AVAILABLE, space_root) {
            let label = if self.price_refetching() { "Fetching prices…" } else { "Re-fetch pricing" };
            row = row.child(small_button("models-refetch-prices".into(), label, theme).on_click(cx.listener(|this, _, _, cx| this.refetch_pricing(cx))));
            if let Some(message) = self.price_message() {
                row = row.child(note_line(message.to_owned(), "models-prices-message", theme.text_faint, theme));
            }
        }
        if !space_root {
            let space_id = self.space_id.clone();
            row = row.child(
                small_button("models-prices-open-space".into(), "Prices are set on the Space root", theme).on_click(cx.listener(
                    move |_, _, _, cx| {
                        cx.emit(DetailsEvent::OpenItem { space_id: space_id.clone(), item_id: SPACE_ROOT_ITEM_ID.into() })
                    },
                )),
            );
        }
        row
    }

    #[allow(clippy::too_many_arguments)]
    fn render_role_row(
        &self,
        role: LaunchRole,
        row: &RoleRow,
        current: &RoleModelSetting,
        editable: bool,
        scope: &SuggestionScope,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = role.as_str();
        let focus = self.models.editor.as_ref().filter(|editor| editor.role == role).map(|editor| editor.focus);
        let selector = format!("models-{key}-row");
        let mut line = div()
            .debug_selector(move || selector.clone())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .w(px(84.0))
                    .flex_none()
                    .text_size(crate::typography::ui_rems(11.5))
                    .text_color(theme.text)
                    .child(role_title(role)),
            );
        let target = self.models_target(cx);
        let mut window = row.window.clone();
        if let Some(harness) = window_unavailable(&self.models.catalogs, &target, row.resolved_model.as_ref()) {
            window.text = format!("Not set on {}", harness_label(harness));
        }
        for (field, cell) in [(Field::Model, &row.model), (Field::Effort, &row.effort), (Field::Window, &window)] {
            line = line.child(self.render_field_chip(role, field, cell, editable, focus == Some(field), theme, cx));
        }
        let note = if self.models_busy(role) { Some(SAVING) } else { self.models.flows.note(role) };
        if let Some(note) = note {
            line = line.child(note_line(note, format!("models-{key}-status"), theme.text_faint, theme));
        }
        let mut column = div().flex().flex_col().gap(px(3.0)).child(line);
        if let Some(cell) = self.render_suggestion_cell(role, current, editable, scope, theme, cx) {
            column = column.child(cell);
        }
        column.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_field_chip(
        &self,
        role: LaunchRole,
        field: Field,
        cell: &Cell,
        editable: bool,
        focused: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let key = role.as_str();
        let mut chip = chip_button(format!("models-{key}-{}", field.key()), cell.text.clone(), focused, editable, theme);
        if editable {
            chip = chip.on_click(cx.listener(move |this, _, window, cx| this.open_models_editor(role, field, window, cx)));
        }
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(chip)
            .child(note_line(cell.badge.clone(), format!("models-{key}-{}-source", field.key()), theme.text_faint, theme))
    }

    fn render_suggestion_cell(
        &self,
        role: LaunchRole,
        current: &RoleModelSetting,
        editable: bool,
        scope: &SuggestionScope,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = role.as_str();
        match self.models.suggestions.suggestion(scope, role) {
            SuggestionState::None => None,
            SuggestionState::Collecting { .. } => {
                Some(note_line("Collecting data", format!("models-{key}-suggestion"), theme.text_faint, theme).into_any_element())
            }
            SuggestionState::Suggested(suggestion) => {
                if !suggestion_visible(current.dismissed.as_deref(), &suggestion) {
                    return None;
                }
                let selector = format!("models-{key}-suggestion");
                let why_open = self.models.why_open.contains(&role);
                let mut chip = div()
                    .debug_selector(move || selector.clone())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .text_size(crate::typography::ui_rems(11.0))
                    .text_color(theme.text)
                    .child(format!("Suggested: {}", suggestion.text()))
                    .child(small_button(format!("models-{key}-why"), "Why", theme).on_click(cx.listener(move |this, _, _, cx| {
                        if !this.models.why_open.remove(&role) {
                            this.models.why_open.insert(role);
                        }
                        cx.notify();
                    })));
                if editable {
                    chip = chip
                        .child(
                            small_button(format!("models-{key}-accept"), "Accept", theme)
                                .on_click(cx.listener(move |this, _, _, cx| this.accept_models_suggestion(role, cx))),
                        )
                        .child(
                            small_button(format!("models-{key}-dismiss"), "Dismiss", theme)
                                .on_click(cx.listener(move |this, _, _, cx| this.dismiss_models_suggestion(role, cx))),
                        );
                }
                let mut cell = div().flex().flex_col().gap(px(2.0)).child(chip);
                if why_open {
                    cell = cell.child(note_line(suggestion.why, format!("models-{key}-why-text"), theme.text_muted, theme));
                }
                Some(cell.into_any_element())
            }
        }
    }

    fn render_models_toast(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (role, flow) = self.models.flows.toast()?;
        let (text, label): (String, Option<SharedString>) = match flow {
            UndoFlow::Offered { record, state, .. } => match state {
                OfferState::Ready => (record.text.to_owned(), Some("Undo".into())),
                OfferState::Sent => (record.text.to_owned(), None),
                OfferState::Failed => (TRANSPORT_FAILURE_PREFIX.to_owned(), Some("Retry".into())),
            },
            UndoFlow::Notice { text, .. } => (text.clone(), None),
            _ => return None,
        };
        Some(
            crate::components::action_toast_with_selectors(
                "models-undo-toast",
                "models-undo".into(),
                "models-undo-close".into(),
                text,
                label,
                cx.listener(move |this, _, _, cx| this.undo_models_change(role, cx)),
                cx.listener(move |this, _, _, cx| {
                    this.models.flows.dismiss(role);
                    cx.notify();
                }),
                theme,
            )
            .into_any_element(),
        )
    }

    fn render_models_editor(
        &mut self,
        editor: &Editor,
        item: Option<&WorkItemView>,
        snapshot: &WorkOutlineSnapshot,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let role = editor.role;
        let key = role.as_str();
        self.load_models_catalog(editor.harness, false, cx);
        let target = self.models_target(cx);
        let effective = effective_model(snapshot, &self.item_id, role, &editor.draft);
        let ladder_model = catalog_entry(&self.models.catalogs, &target, effective.as_ref()).cloned();
        let catalog_state = self.models.catalogs.state(&target, editor.harness).cloned();
        let transport_failed = self
            .models
            .ops
            .get(&(self.item_id.clone(), role))
            .is_some_and(|op| op.transport_failed);
        let busy = self.models_busy(role);
        let harness = editor.harness;
        let harness_key = harness_name(harness);

        let field_block = |field: Field, theme: &Theme| {
            let selector = format!("models-edit-{}", field.key());
            div()
                .debug_selector(move || selector.clone())
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(crate::components::outline_execution_line(
                    field.title().to_owned(),
                    11.0,
                    if editor.focus == field { theme.text } else { theme.text_muted },
                    theme,
                ))
        };

        // Model
        let model_modes = mode_choices(&editor.draft.model, inherit_label(snapshot, &self.item_id, role, Field::Model), AUTO_SELECTABLE);
        let mut model_block = field_block(Field::Model, theme).child(self.render_mode_row(Field::Model, model_modes, theme, cx));
        let mut rail = div().flex().flex_wrap().gap(px(4.0));
        for candidate in selectable_harnesses() {
            rail = rail.child(
                chip_button(
                    format!("models-edit-harness-{}", harness_name(candidate)),
                    harness_label(candidate),
                    candidate == harness,
                    true,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.switch_models_harness(candidate, cx))),
            );
        }
        model_block = model_block.child(rail);
        let own_default = StandingRoleModel { harness: harness_key.clone(), model: None };
        let selected_of = |value: &StandingRoleModel| editor.draft.model == FieldSetting::Value(value.clone());
        let mut list = div().flex().flex_wrap().gap(px(4.0)).child(
            chip_button(
                "models-edit-model-harness-default".into(),
                format!("{} default", harness_label(harness)),
                selected_of(&own_default),
                true,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let value = own_default.clone();
                this.edit_models_draft(cx, move |draft| draft.model = FieldSetting::Value(value));
            })),
        );
        match catalog_state {
            None | Some(CatalogState::Loading) => {
                model_block = model_block.child(note_line("Loading models\u{2026}", "models-loading", theme.text_faint, theme));
            }
            Some(CatalogState::Failed(error)) => {
                model_block = model_block.child(
                    crate::components::outline_detail_row(theme)
                        .flex_wrap()
                        .child(note_line(
                            format!("Could not load the model list: {error}"),
                            "models-catalog-error",
                            theme.text_faint,
                            theme,
                        ))
                        .child(
                            small_button("models-catalog-retry".into(), "Retry", theme)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.load_models_catalog(harness, true, cx);
                                    cx.notify();
                                })),
                        ),
                );
            }
            Some(CatalogState::Ready(models)) => {
                for model in &models {
                    let value = StandingRoleModel { harness: harness_key.clone(), model: Some(model.id.clone()) };
                    let no_price = shows_no_price(self.models.prices.as_ref(), &harness_key, &model.id);
                    let label = if no_price { format!("{} \u{b7} no price", model.label) } else { model.label.clone() };
                    list = list.child(
                        chip_button(format!("models-edit-model-{}", model.id), label, selected_of(&value), true, theme)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let value = value.clone();
                                this.edit_models_draft(cx, move |draft| draft.model = FieldSetting::Value(value));
                            })),
                    );
                }
                if let FieldSetting::Value(current) = &editor.draft.model
                    && current.harness == harness_key
                    && let Some(id) = &current.model
                    && !models.iter().any(|model| &model.id == id)
                {
                    list = list.child(chip_button(format!("models-edit-model-{id}"), format!("{id} (not in the model list)"), true, true, theme));
                }
                if models.is_empty() {
                    model_block = model_block.child(note_line(
                        format!("{} lists no models on this device.", harness_label(harness)),
                        "models-catalog-empty",
                        theme.text_faint,
                        theme,
                    ));
                }
                model_block = model_block.child(
                    small_button("models-reload".into(), "Reload models", theme).on_click(cx.listener(move |this, _, _, cx| {
                        this.load_models_catalog(harness, true, cx);
                        cx.notify();
                    })),
                );
            }
        }
        model_block = model_block.child(list);

        // Effort
        let effort_modes = mode_choices(&editor.draft.effort, inherit_label(snapshot, &self.item_id, role, Field::Effort), AUTO_SELECTABLE);
        let mut effort_block = field_block(Field::Effort, theme).child(self.render_mode_row(Field::Effort, effort_modes, theme, cx));
        let mut efforts = div().flex().flex_wrap().gap(px(4.0));
        for level in editor_effort_choices(&self.models.catalogs, &self.models.harness_levels, &target, effective.as_ref(), harness) {
            efforts = efforts.child(
                chip_button(
                    format!("models-edit-effort-{}", reasoning_label(level).to_ascii_lowercase()),
                    reasoning_label(level),
                    editor.draft.effort == FieldSetting::Value(level),
                    true,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.edit_models_draft(cx, move |draft| draft.effort = FieldSetting::Value(level)))),
            );
        }
        effort_block = effort_block.child(efforts);

        // Window
        let window_modes = mode_choices(&editor.draft.window, inherit_label(snapshot, &self.item_id, role, Field::Window), AUTO_SELECTABLE);
        let mut window_block = field_block(Field::Window, theme).child(self.render_mode_row(Field::Window, window_modes, theme, cx));
        let mut sizes = div().flex().flex_wrap().gap(px(4.0));
        for size in window_choices(ladder_model.as_ref()) {
            sizes = sizes.child(
                chip_button(
                    format!("models-edit-window-{size}"),
                    window_label(size),
                    editor.draft.window == FieldSetting::Value(size),
                    true,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.edit_models_draft(cx, move |draft| draft.window = FieldSetting::Value(size)))),
            );
        }
        window_block = window_block.child(sizes);

        let mut footer = crate::components::outline_detail_row(theme).flex_wrap().child(
            crate::work_outline::hints::details_button("models-save", "Save", theme)
                .debug_selector(|| "models-save".into())
                .on_click(cx.listener(|this, _, _, cx| this.save_models_editor(cx))),
        );
        footer = footer.child(
            crate::work_outline::hints::details_button("models-cancel", "Cancel", theme)
                .debug_selector(|| "models-cancel".into())
                .on_click(cx.listener(|this, _, _, cx| this.close_models_editor(cx))),
        );
        if busy {
            footer = footer.child(note_line(SAVING, "models-editor-saving", theme.text_faint, theme));
        }
        if transport_failed {
            footer = footer
                .child(note_line(TRANSPORT_FAILURE_PREFIX, "models-editor-unreachable", theme.warning, theme))
                .child(
                    small_button("models-save-retry".into(), "Retry", theme).on_click(cx.listener(|this, _, _, cx| this.save_models_editor(cx))),
                );
        }
        let selector = format!("models-edit-{key}");
        let mut card = div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(8.0))
            .border_1()
            .border_color(theme.border)
            .rounded(px(6.0))
            .bg(theme.surface_card)
            .child(crate::components::outline_execution_line(
                format!("{} default \u{b7} {}", role_title(role), scope_label(item)),
                11.5,
                theme.text,
                theme,
            ))
            .child(model_block)
            .child(effort_block)
            .child(window_block)
            .child(note_line(
                format!("Auto: {AUTO_UNAVAILABLE}"),
                "models-edit-auto-note",
                theme.text_faint,
                theme,
            ));
        if let Some(error) = &editor.error {
            card = card.child(note_line(error.clone(), "models-editor-error", theme.warning, theme));
        }
        card.child(footer).into_any_element()
    }

    fn render_mode_row(&self, field: Field, choices: [ModeChoice; 2], theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mut row = div().flex().flex_wrap().gap(px(4.0));
        for choice in choices {
            let auto = choice.key == "auto";
            let mut chip = chip_button(format!("models-edit-{}-{}", field.key(), choice.key), choice.label, choice.selected, choice.enabled, theme);
            if choice.enabled {
                chip = chip.on_click(cx.listener(move |this, _, _, cx| this.set_models_mode(field, auto, cx)));
            }
            row = row.child(chip);
        }
        row
    }

    /// Install a fixture suggestion for `role` in place of the stub source (tests).
    #[cfg(test)]
    pub(crate) fn seed_suggestion_for_test(
        &mut self,
        role: LaunchRole,
        model: Option<StandingRoleModel>,
        effort: Option<ReasoningLevel>,
        window: Option<u64>,
        fingerprint: &str,
    ) {
        let suggestion = Suggestion {
            model,
            effort,
            window,
            fingerprint: fingerprint.into(),
            why: "Seeded for the test".into(),
            from_all_projects: false,
        };
        self.models.suggestions = Box::new(FixtureSuggestions(HashMap::from([(role, suggestion)])));
    }
}

/// The Claude Code models the editor preview lists, so the card shows its model list, efforts and
/// window sizes without an engine to ask.
#[cfg(feature = "snapshot")]
fn preview_catalog() -> Vec<Model> {
    let ladder = [ReasoningLevel::Low, ReasoningLevel::Medium, ReasoningLevel::High, ReasoningLevel::XHigh, ReasoningLevel::Max];
    let window = || mast_proto::ModelOption {
        id: "contextWindow".into(),
        label: "Context window".into(),
        choices: ["200k", "1m"]
            .into_iter()
            .map(|id| ModelOptionChoice { id: id.into(), label: id.to_ascii_uppercase() })
            .collect(),
        default_choice: "200k".into(),
    };
    let row = |id: &str, label: &str, levels: &[ReasoningLevel], options: Vec<mast_proto::ModelOption>| Model {
        id: id.into(),
        label: label.into(),
        description: None,
        reasoning_levels: levels.to_vec(),
        options,
    };
    vec![
        row("claude-opus-5-5", "Opus 5.5", &ladder, vec![window()]),
        row("claude-sonnet-5-5", "Sonnet 5.5", &ladder[..4], vec![window()]),
        row("claude-haiku-5-5", "Haiku 5.5", &ladder[..3], vec![window()]),
    ]
}

#[cfg(feature = "snapshot")]
impl WorkItemDetails {
    /// Preview: the Worker editor open on its Model field, with `preview_catalog` already loaded.
    /// Call after `set_data`. It does what `open_models_editor` does without the engine request,
    /// and records the scope so the first draw does not close the editor as another item's.
    pub(crate) fn set_preview_models_editor(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else { return };
        let role = LaunchRole::Worker;
        let opened = current_setting(&snapshot, &self.item_id, role).unwrap_or_default();
        let draft = Draft::from_setting(&opened);
        let effective = effective_model(&snapshot, &self.item_id, role, &draft);
        let harness = self.models.catalogs.viewed(&self.models_view_key(role), effective.as_ref());
        let target = self.models_target(cx);
        if self.models.catalogs.begin_load(&target, harness, false, Instant::now()) {
            self.models.catalogs.finish(&target, harness, Ok(preview_catalog()), Instant::now());
        }
        self.models.scope = Some(self.item_id.clone());
        self.models.editor = Some(Editor { role, focus: Field::Model, opened, draft, harness, error: None });
        cx.notify();
    }
}

/// A source that suggests what the test put in it.
#[cfg(test)]
struct FixtureSuggestions(HashMap<LaunchRole, Suggestion>);

#[cfg(test)]
impl SuggestionSource for FixtureSuggestions {
    fn suggestion(&self, _scope: &SuggestionScope, role: LaunchRole) -> SuggestionState {
        self.0.get(&role).cloned().map_or(SuggestionState::None, SuggestionState::Suggested)
    }
}

/// A synced price table listing the given `(harness, model)` pairs.
#[cfg(test)]
struct FixturePrices {
    date: String,
    priced: Vec<(String, String)>,
}

#[cfg(test)]
impl PriceLookup for FixturePrices {
    fn state(&self) -> PriceState {
        PriceState::Synced { date: self.date.clone() }
    }

    fn has_price(&self, harness: &str, model: &str) -> bool {
        self.priced.iter().any(|(h, m)| h == harness && m == model)
    }
}

#[cfg(test)]
#[path = "details_models_tests.rs"]
mod tests;
