//! The model, reasoning effort and context window a launch starts with, from
//! the per-role defaults on the item tree and the Space (see
//! `mast_proto::model_defaults` for the precedence). One function serves every
//! launch path that has a work-item snapshot; a launch with nothing configured
//! comes out as it did before role defaults existed. A resolved window is
//! worked out from the sizes the harness's catalog offers for the launch's
//! model. A model whose catalog entry lists no window option starts without
//! one, with a note. Where a model does offer windows, a wanted size above the
//! largest launches at that largest with a note, an exact size is applied, and
//! any other size at or below the largest is rounded up to the smallest size
//! offered above it, with a note.
//! The built-in default (200K) lives in `mast_proto`, not here.

use mast_proto::work_outline::WorkOutlineSnapshot;
use mast_proto::{
    ChatConfig, CreateChatForWorkItemParams, ExplicitChoice, HarnessId, LaunchRole, Model, ReasoningLevel,
    SandboxLevel, StandingRoleModel, resolve_layers,
};

pub(crate) const CONTEXT_WINDOW_OPTION: &str = "contextWindow";

/// A window size as a catalog spells it: `272000`, `200k`, `1M`.
fn parse_window(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase();
    if let Some(thousands) = text.strip_suffix('k') {
        return thousands.parse::<u64>().ok()?.checked_mul(1_000);
    }
    if let Some(millions) = text.strip_suffix('m') {
        return millions.parse::<u64>().ok()?.checked_mul(1_000_000);
    }
    text.parse().ok()
}

/// The `contextWindow` sizes a catalog lists for `model` (the harness's first
/// model when none is named), as (tokens, choice id) from smallest, or empty
/// when the model lists none. The choice id is what a launch stores, so it is
/// always a value the harness accepts.
pub(crate) fn offered_windows(models: &[Model], model: Option<&str>) -> Vec<(u64, String)> {
    let entry = match model {
        Some(id) => models.iter().find(|m| m.id == id),
        None => models.first(),
    };
    let mut sizes: Vec<(u64, String)> = entry
        .and_then(|m| m.options.iter().find(|o| o.id == CONTEXT_WINDOW_OPTION))
        .map(|option| {
            option
                .choices
                .iter()
                .filter_map(|c| Some((parse_window(&c.id).or_else(|| parse_window(&c.label))?, c.id.clone())))
                .collect()
        })
        .unwrap_or_default();
    sizes.sort_by_key(|(tokens, _)| *tokens);
    sizes.dedup_by_key(|(tokens, _)| *tokens);
    sizes
}

/// What a resolved window default becomes on a model that offers `offered`.
enum Window {
    /// The model offers exactly the wanted size (its choice id).
    Applied(String),
    /// The wanted size is above the model's largest: the largest, with a note.
    Clamped(u64, String),
    /// The model offers no window option, so there is nothing to set.
    NotOffered,
    /// The wanted size is between offered sizes or below the smallest: the
    /// smallest offered size above it, with a note.
    RoundedUp(u64, String),
}

/// Harnesses known to apply a context window, for which an unreadable catalog
/// refuses a launch that wants one. Any other harness is judged by what its
/// catalog lists (see `Sessions::window_catalog`).
pub(crate) fn always_takes_a_window(harness: HarnessId) -> bool {
    matches!(harness, HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::Antigravity)
}

/// Whether any model in `models` lists a window option.
pub(crate) fn lists_a_window(models: &[Model]) -> bool {
    models.iter().any(|m| !offered_windows(models, Some(&m.id)).is_empty())
}

fn applied_window(wanted: u64, offered: &[(u64, String)]) -> Window {
    let Some((largest, largest_choice)) = offered.last() else { return Window::NotOffered };
    match offered.iter().find(|(size, _)| *size >= wanted) {
        Some((size, choice)) if *size == wanted => Window::Applied(choice.clone()),
        Some((size, choice)) => Window::RoundedUp(*size, choice.clone()),
        None => Window::Clamped(*largest, largest_choice.clone()),
    }
}

/// The role a launch plays: a standing role's own, a role the caller named, or
/// a worker for any other child of a chat. A launch with no parent chat and no
/// role is a user start, which has no defaults.
pub(crate) fn launch_role(p: &CreateChatForWorkItemParams) -> Option<LaunchRole> {
    if let Some(kind) = p.standing_role {
        return Some(LaunchRole::of_standing_role(kind));
    }
    match p.launch_role {
        Some(LaunchRole::Unknown) | None => p.parent_chat_id.is_some().then_some(LaunchRole::Worker),
        Some(role) => Some(role),
    }
}

/// The role of a `hand_off_orchestrator` successor: a coordinator when its
/// source holds no standing role (neither a Manager, Lead nor assistant, now
/// or as a rotated predecessor). A standing-role successor is left unnamed, as
/// before, so it keeps its own role and its retries hash the same.
pub(crate) fn orchestrator_successor_role(holds_standing_role: bool) -> Option<LaunchRole> {
    (!holds_standing_role).then_some(LaunchRole::Coordinator)
}

/// The launch role of the `hand_off_orchestrator` successor `operation_id`
/// makes from `source`. The first attempt decides it and records the choice,
/// so every retry of that operation names the same role and hashes the same,
/// even after the successor later became a Manager or the role moved on.
pub(crate) fn hand_off_successor_role(
    workspace: &crate::workspace_host::WorkspaceHost,
    source: &mast_proto::Chat,
    operation_id: &str,
) -> Option<LaunchRole> {
    let key = |choice: &str| format!("handOffLaunchRole:{operation_id}:{choice}");
    if workspace.ledger_holds(&key("coordinator")) {
        return Some(LaunchRole::Coordinator);
    }
    if workspace.ledger_holds(&key("standing")) {
        return None;
    }
    // An operation an older build already claimed recorded no role and hashed
    // its inputs without one: its retry keeps the role absent, so it replays.
    if workspace.ledger_holds(&crate::work_outline_launch::ledger_launch_key(operation_id)) {
        if let Err(error) = workspace.ledger_mark(&key("standing")) {
            tracing::warn!(operation = %operation_id, %error, "could not record the hand-off's launch role");
        }
        return None;
    }
    // A current Manager always launches a standing successor. Defer any
    // ledger write until the launch has passed its instruction preflight.
    if workspace.standing_role_of_chat(&source.id)
        .is_some_and(|role| role.role == mast_proto::StandingRoleKind::Manager)
    {
        return None;
    }
    let holds = holds_standing_role(workspace, source, operation_id);
    if let Err(error) = workspace.ledger_mark(&key(if holds { "standing" } else { "coordinator" })) {
        tracing::warn!(operation = %operation_id, %error, "could not record the hand-off's launch role");
    }
    orchestrator_successor_role(holds)
}

/// Whether `source` holds a standing role, for [`orchestrator_successor_role`].
/// A retry runs after the hand-off moved the role, and maybe after the
/// successor handed off again (a peer Lead's registration moves along each
/// time), so the chain from `source` through each `handOffFrom` successor,
/// and the successor `operation_id` derives, are all asked: the retry then
/// names the role its first attempt did and its inputs hash the same.
pub(crate) fn holds_standing_role(
    workspace: &crate::workspace_host::WorkspaceHost,
    source: &mast_proto::Chat,
    operation_id: &str,
) -> bool {
    let holds = |chat: &str| workspace.standing_role_of_chat(chat).is_some() || workspace.peer_lead_item(chat).is_some();
    if source.is_standing_role_predecessor() || holds(&source.id) {
        return true;
    }
    let derived = mast_proto::work_outline::derive_id(operation_id, mast_proto::work_outline::roles::CHAT);
    if holds(&derived) {
        return true;
    }
    let chats: Vec<(String, Option<String>)> = workspace
        .read_chats()
        .unwrap_or_default()
        .into_iter()
        .map(|chat| (chat.id, chat.hand_off_from))
        .collect();
    successor_chain(&chats, &source.id).iter().chain(successor_chain(&chats, &derived).iter()).any(|chat| holds(chat))
}

/// The chats that continued `from`, in order, following each chat's
/// `handOffFrom` (given as `(id, hand_off_from)` pairs).
fn successor_chain(chats: &[(String, Option<String>)], from: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = from.to_owned();
    // Bounded: a bad row can't loop the walk.
    for _ in 0..64 {
        let Some((next, _)) = chats.iter().find(|(_, from)| from.as_deref() == Some(current.as_str())) else { break };
        if chain.contains(next) {
            break;
        }
        chain.push(next.clone());
        current = next.clone();
    }
    chain
}

/// The layers of `role` for `item_id`, nearest first. A reviewer with no
/// default of its own follows the worker's Space default, and so does a
/// coordinator with a parent (`worker_fallback`), which launched as a worker
/// before the coordinator role existed.
pub(crate) fn role_layers(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    role: LaunchRole,
    worker_fallback: bool,
) -> Vec<mast_proto::ModelLayer> {
    let mut layers = mast_proto::layers_for(snapshot, item_id, role);
    if (role == LaunchRole::Reviewer || (role == LaunchRole::Coordinator && worker_fallback))
        && let Some(worker_space) = mast_proto::layers_for(snapshot, item_id, LaunchRole::Worker).pop()
    {
        layers.push(worker_space);
    }
    layers
}

/// The model a configured Reviewer default resolves to for `item_id`, as a
/// harness and model. `None` when nothing is configured: the launch then picks
/// its own harness, exactly as before role defaults. The one reviewer-config
/// seam review dispatch and the spec audit share.
pub(crate) fn reviewer_default(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
) -> Option<(HarnessId, Option<String>)> {
    let resolved = resolve_layers(&role_layers(snapshot, item_id, LaunchRole::Reviewer, false), &ExplicitChoice::default());
    let model = resolved.model.value?;
    harness_of(&model).map(|harness| (harness, model.model))
}

/// The Worker model the Space and project role settings give `item_id`,
/// `None` when nothing is configured.
pub(crate) fn worker_default(snapshot: &WorkOutlineSnapshot, item_id: &str) -> Option<StandingRoleModel> {
    resolve_layers(&role_layers(snapshot, item_id, LaunchRole::Worker, false), &ExplicitChoice::default()).model.value
}

/// What a harness supports: its reasoning levels, or `None` when it is not
/// registered on this host.
pub(crate) type HarnessLevels<'a> = &'a dyn Fn(HarnessId) -> Option<Vec<ReasoningLevel>>;

/// The context windows a harness offers for a model (`None` names the
/// harness's default), as (tokens, choice id); empty when it offers none.
pub(crate) type WindowChoices<'a> = &'a dyn Fn(HarnessId, Option<&str>) -> Vec<(u64, String)>;

/// The largest supported level at or below `wanted`, else `None`.
fn lowered(wanted: ReasoningLevel, supported: &[ReasoningLevel]) -> Option<ReasoningLevel> {
    supported.iter().copied().filter(|level| *level <= wanted).max()
}

fn harness_name(harness: HarnessId) -> String {
    serde_json::to_value(harness)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{harness:?}"))
}

fn harness_of(model: &StandingRoleModel) -> Option<HarnessId> {
    serde_json::from_value(serde_json::Value::String(model.harness.clone())).ok()
}

/// The harness of `role`'s resolved default model for `item_id`, when this
/// host offers it: the harness a launch with no config and no stored retry
/// runs on (else the host's default harness). An `item_id` not in the
/// snapshot resolves the Space's default alone, as a new top-level item does.
pub(crate) fn role_default_harness(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    role: LaunchRole,
    worker_fallback: bool,
    levels_of: HarnessLevels<'_>,
) -> Option<HarnessId> {
    resolve_layers(&role_layers(snapshot, item_id, role, worker_fallback), &ExplicitChoice::default())
        .model
        .value
        .as_ref()
        .and_then(harness_of)
        .filter(|harness| levels_of(*harness).is_some())
}

/// `p` with its config filled from the launch's role defaults, and the notes
/// that say what the host changed to fit the harness.
///
/// A retry (`stored` is the config the first attempt stored, same harness)
/// reuses that config and resolves nothing, so the chat row and its first turn
/// never differ after a default changes in between. A hand-off successor
/// (`successor`) keeps its frozen intent: only its empty model is filled. With
/// no `snapshot` no configured default can be read, but a worker-like launch
/// still starts on the built-in worker model, never the harness default.
#[allow(clippy::too_many_arguments)]
pub(crate) fn with_role_defaults(
    p: &CreateChatForWorkItemParams,
    default_harness: HarnessId,
    chat_id: &str,
    snapshot: Option<&WorkOutlineSnapshot>,
    stored: Option<&ChatConfig>,
    successor: bool,
    levels_of: HarnessLevels<'_>,
    choices_of: WindowChoices<'_>,
) -> Result<(CreateChatForWorkItemParams, Vec<String>), String> {
    let mut p = p.clone();
    let mut notes = Vec::new();
    let role = launch_role(&p);
    // A launch that names no config runs on the harness its retry stored, else
    // on the harness of its resolved role default when this host offers it,
    // else on the host's default harness.
    let unconfigured_harness = match (stored, role, snapshot) {
        _ if p.config.is_some() => default_harness,
        (Some(stored), _, _) => stored.harness,
        (None, Some(role), Some(snapshot)) => {
            role_default_harness(snapshot, &p.work_item_id, role, p.parent_chat_id.is_some(), levels_of)
                .unwrap_or(default_harness)
        }
        _ => default_harness,
    };
    let mut config = p.config.take().unwrap_or_else(|| ChatConfig {
        approval_rules: false,
        harness: unconfigured_harness,
        model: None,
        reasoning: None,
        model_options: Default::default(),
        sandbox: SandboxLevel::WorkspaceWrite,
        auto_approve: false,
    });
    let model_requested = config.model.as_deref().is_some_and(|m| !m.trim().is_empty());
    let stored = stored.filter(|stored| stored.harness == config.harness);
    let mut window_default = None;

    if let Some(stored) = stored {
        if !model_requested {
            config.model = stored.model.clone().filter(|m| !m.trim().is_empty());
        }
        if config.reasoning.is_none() {
            config.reasoning = stored.reasoning;
        }
        if !config.model_options.contains_key(CONTEXT_WINDOW_OPTION)
            && let Some(window) = stored.model_options.get(CONTEXT_WINDOW_OPTION)
        {
            config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), window.clone());
        }
    } else if let (Some(role), Some(snapshot)) = (role, snapshot) {
        let layers = role_layers(snapshot, &p.work_item_id, role, p.parent_chat_id.is_some());
        let explicit = ExplicitChoice {
            model: model_requested.then(|| StandingRoleModel {
                harness: harness_name(config.harness),
                model: config.model.clone(),
            }),
            effort: config.reasoning,
            context_window: config
                .model_options
                .get(CONTEXT_WINDOW_OPTION)
                .and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_u64())),
            experiment_pin: None,
        };
        let resolved = resolve_layers(&layers, &explicit);
        if !successor {
            if config.reasoning.is_none()
                && let Some(wanted) = resolved.effort.value
            {
                match levels_of(config.harness).as_deref().and_then(|levels| lowered(wanted, levels)) {
                    Some(level) => {
                        if level != wanted {
                            notes.push(format!(
                                "The {} default effort {wanted:?} is not offered on {}; started at {level:?}.",
                                role.as_str(),
                                harness_name(config.harness)
                            ));
                        }
                        config.reasoning = Some(level);
                    }
                    None => notes.push(format!(
                        "The {} default effort {wanted:?} is not offered on {}; started without one.",
                        role.as_str(),
                        harness_name(config.harness)
                    )),
                }
            }
            if !config.model_options.contains_key(CONTEXT_WINDOW_OPTION) {
                window_default = resolved.context_window.value;
            }
        }
        if !model_requested
            && let Some(model) = resolved.model.value
        {
            match harness_of(&model) {
                Some(harness) if harness == config.harness => {
                    config.model = model.model.clone().filter(|m| !m.trim().is_empty());
                }
                Some(harness) if levels_of(harness).is_some() => notes.push(format!(
                    "The {} default model is for {}; this launch runs on {}, so it was not applied.",
                    role.as_str(),
                    harness_name(harness),
                    harness_name(config.harness)
                )),
                _ => notes.push(format!(
                    "The {} default model names harness {:?}, which this host does not offer.",
                    role.as_str(),
                    model.harness
                )),
            }
        }
    }

    // A worker or reviewer with no model of any kind starts on the built-in
    // worker model, and so does a coordinator successor with a parent, as it
    // did when it launched as a worker; every other launch takes the harness
    // default.
    let worker_like = role == Some(LaunchRole::Reviewer)
        || (matches!(role, Some(LaunchRole::Worker | LaunchRole::Coordinator)) && p.parent_chat_id.is_some());
    if config.fill_role_default_model(worker_like.then_some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL)) {
        tracing::debug!(chat = %chat_id, "work item launch had no model; filled in the role default");
    }
    if let (Some(wanted), Some(role)) = (window_default, role) {
        // After the model is final: the offered sizes belong to that model.
        let offered = choices_of(config.harness, config.model.as_deref());
        let harness = harness_name(config.harness);
        match applied_window(wanted, &offered) {
            Window::Applied(choice) => {
                config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), choice.into());
            }
            Window::Clamped(size, choice) => {
                notes.push(format!(
                    "The {} default context window {wanted} is above what {} offers on {harness}; started at {size}.",
                    role.as_str(),
                    config.model.as_deref().unwrap_or("the default model"),
                ));
                config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), choice.into());
            }
            Window::RoundedUp(size, choice) => {
                notes.push(format!(
                    "The {} default context window {wanted} is not offered by {} on {harness}; started at the next size up, {size}.",
                    role.as_str(),
                    config.model.as_deref().unwrap_or("the default model"),
                ));
                config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), choice.into());
            }
            Window::NotOffered => notes.push(format!(
                "The {} default context window {wanted} is not offered on {harness}; no window is set, so it stays at the harness default (200K on Claude).",
                role.as_str()
            )),
        }
    }
    p.config = Some(config);
    Ok((p, notes))
}

#[cfg(test)]
mod tests {
    use mast_proto::work_outline::WorkOutlineSpaceSettings;
    use mast_proto::{FieldSetting, RoleModelSetting, StandingRoleKind};
    use ReasoningLevel::{High, Low, Medium};

    use super::*;

    fn params(config: Option<ChatConfig>) -> CreateChatForWorkItemParams {
        CreateChatForWorkItemParams {
            work_item_id: "item".into(),
            initial_prompt: mast_proto::WorkItemPrompt { text: "go".into(), attachments: Vec::new() },
            config,
            execution_override: None,
            worktree_choice: None,
            operation_id: "op".into(),
            parent_chat_id: None,
            target_device_id: None,
            account_id: None,
            standing_role: None,
            launch_role: None,
        }
    }

    fn config(harness: HarnessId) -> ChatConfig {
        ChatConfig {
            approval_rules: false,
            harness,
            model: None,
            reasoning: None,
            model_options: Default::default(),
            sandbox: SandboxLevel::WorkspaceWrite,
            auto_approve: false,
        }
    }

    fn worker(harness: HarnessId) -> CreateChatForWorkItemParams {
        let mut p = params(Some(config(harness)));
        p.parent_chat_id = Some("manager".into());
        p
    }

    fn snapshot(settings: WorkOutlineSpaceSettings) -> WorkOutlineSnapshot {
        WorkOutlineSnapshot { space_settings: settings, ..Default::default() }
    }

    fn levels(harness: HarnessId) -> Option<Vec<ReasoningLevel>> {
        match harness {
            HarnessId::Codex => Some(vec![Low, Medium, High]),
            HarnessId::ClaudeCode => Some(vec![Low, Medium, High, ReasoningLevel::XHigh]),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn with_role_defaults(
        p: &CreateChatForWorkItemParams,
        default_harness: HarnessId,
        chat_id: &str,
        snapshot: Option<&WorkOutlineSnapshot>,
        stored: Option<&ChatConfig>,
        successor: bool,
        levels_of: HarnessLevels<'_>,
        choices_of: WindowChoices<'_>,
    ) -> (CreateChatForWorkItemParams, Vec<String>) {
        super::with_role_defaults(p, default_harness, chat_id, snapshot, stored, successor, levels_of, choices_of).unwrap()
    }

    fn windows(harness: HarnessId, _model: Option<&str>) -> Vec<(u64, String)> {
        let sizes: &[u64] = match harness {
            HarnessId::Codex => &[128_000, 200_000, 272_000],
            HarnessId::ClaudeCode | HarnessId::Antigravity => &[200_000, 1_000_000],
            _ => &[],
        };
        sizes
            .iter()
            .map(|n| (*n, if n % 1_000_000 == 0 { format!("{}m", n / 1_000_000) } else if harness == HarnessId::ClaudeCode { format!("{}k", n / 1_000) } else { n.to_string() }))
            .collect()
    }

    fn run(
        p: &CreateChatForWorkItemParams,
        settings: Option<WorkOutlineSpaceSettings>,
    ) -> (ChatConfig, Vec<String>) {
        try_run(p, settings).unwrap()
    }

    fn try_run(
        p: &CreateChatForWorkItemParams,
        settings: Option<WorkOutlineSpaceSettings>,
    ) -> Result<(ChatConfig, Vec<String>), String> {
        let snapshot = settings.map(snapshot);
        let (p, notes) = super::with_role_defaults(p, HarnessId::ClaudeCode, "chat", snapshot.as_ref(), None, false, &levels, &windows)?;
        Ok((p.config.unwrap(), notes))
    }

    fn role_setting(role: LaunchRole, setting: RoleModelSetting) -> WorkOutlineSpaceSettings {
        let mut settings = WorkOutlineSpaceSettings::default();
        settings.role_model_defaults.set(role, setting);
        settings
    }

    fn model(name: &str) -> FieldSetting<StandingRoleModel> {
        FieldSetting::Value(StandingRoleModel { harness: "claude-code".into(), model: Some(name.into()) })
    }

    #[test]
    fn nothing_configured_leaves_every_launch_as_it_was() {
        let settings = WorkOutlineSpaceSettings::default();
        let (c, notes) = run(&worker(HarnessId::ClaudeCode), Some(settings.clone()));
        assert_eq!(c.model.as_deref(), Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL));
        assert!(c.reasoning.is_none() && notes.is_empty());
        assert_eq!(c.model_options["contextWindow"], "200k", "a Claude launch is capped at 200k");
        let mut manager = worker(HarnessId::ClaudeCode);
        manager.standing_role = Some(StandingRoleKind::Manager);
        manager.parent_chat_id = None;
        assert_eq!(run(&manager, Some(settings.clone())).0.model.as_deref(), Some("claude-opus-5-5"));
        let mut user = worker(HarnessId::ClaudeCode);
        user.parent_chat_id = None;
        assert_eq!(run(&user, Some(settings.clone())).0.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(run(&worker(HarnessId::Codex), Some(settings)).0.model, None, "role defaults never reach other harnesses");
        let (absent, _) = run(&params(None), None);
        assert_eq!(absent.harness, HarnessId::ClaudeCode);
        assert_eq!(absent.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn a_launch_role_comes_from_the_standing_role_the_named_role_or_a_parent() {
        let mut p = params(None);
        assert_eq!(launch_role(&p), None);
        p.parent_chat_id = Some("m".into());
        assert_eq!(launch_role(&p), Some(LaunchRole::Worker));
        p.launch_role = Some(LaunchRole::Unknown);
        assert_eq!(launch_role(&p), Some(LaunchRole::Worker), "an unknown role falls back to worker");
        p.launch_role = Some(LaunchRole::Reviewer);
        assert_eq!(launch_role(&p), Some(LaunchRole::Reviewer));
        p.standing_role = Some(StandingRoleKind::Lead);
        assert_eq!(launch_role(&p), Some(LaunchRole::Lead));
    }

    #[test]
    fn configured_defaults_apply_and_an_explicit_model_wins() {
        let settings = WorkOutlineSpaceSettings {
            worker_default_model: Some("claude-haiku-5-5".into()),
            manager_default_model: Some("claude-sonnet-5-5".into()),
            ..Default::default()
        };
        assert_eq!(run(&worker(HarnessId::ClaudeCode), Some(settings.clone())).0.model.as_deref(), Some("claude-haiku-5-5"));
        let mut manager = worker(HarnessId::ClaudeCode);
        manager.standing_role = Some(StandingRoleKind::Manager);
        assert_eq!(run(&manager, Some(settings.clone())).0.model.as_deref(), Some("claude-sonnet-5-5"));
        let mut explicit = worker(HarnessId::ClaudeCode);
        explicit.config.as_mut().unwrap().model = Some("claude-opus-5-5".into());
        assert_eq!(run(&explicit, Some(settings)).0.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn a_reviewer_takes_its_own_default_else_the_workers_else_the_built_in() {
        let mut reviewer = worker(HarnessId::ClaudeCode);
        reviewer.launch_role = Some(LaunchRole::Reviewer);
        let none = WorkOutlineSpaceSettings::default();
        assert_eq!(run(&reviewer, Some(none.clone())).0.model.as_deref(), Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL));
        let worker_only = WorkOutlineSpaceSettings { worker_default_model: Some("w".into()), ..none };
        assert_eq!(run(&reviewer, Some(worker_only.clone())).0.model.as_deref(), Some("w"));
        let mut both = worker_only;
        both.role_model_defaults.set(
            LaunchRole::Reviewer,
            RoleModelSetting { model: model("r"), ..Default::default() },
        );
        assert_eq!(run(&reviewer, Some(both.clone())).0.model.as_deref(), Some("r"));
        assert_eq!(run(&worker(HarnessId::ClaudeCode), Some(both)).0.model.as_deref(), Some("w"), "never reaches a worker");
        // With no snapshot no configured default can be read, but a reviewer
        // is still worker-like and starts on the built-in worker model.
        assert_eq!(run(&reviewer, None).0.model.as_deref(), Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL), "no snapshot");
    }

    #[test]
    fn an_unsupported_effort_is_lowered_and_noted_and_an_unlisted_one_dropped() {
        let settings = role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(ReasoningLevel::Ultra), ..Default::default() },
        );
        let (c, notes) = run(&worker(HarnessId::Codex), Some(settings.clone()));
        assert_eq!(c.reasoning, Some(High));
        let effort: Vec<_> = notes.iter().filter(|n| !n.contains("context window")).collect();
        assert_eq!(effort.len(), 1, "{notes:?}");
        assert!(effort[0].contains("Ultra") && effort[0].contains("High"), "{notes:?}");
        let (supported, notes) = run(&worker(HarnessId::ClaudeCode), Some(role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(Medium), ..Default::default() },
        )));
        assert_eq!(supported.reasoning, Some(Medium));
        assert!(notes.is_empty());
        let (c, notes) = run(&worker(HarnessId::Mock), Some(settings));
        assert_eq!(c.reasoning, None);
        assert_eq!(notes.len(), 2, "no effort and no window option on a harness that lists neither");
        assert!(!c.model_options.contains_key("contextWindow"));
        let mut explicit = worker(HarnessId::Codex);
        explicit.config.as_mut().unwrap().reasoning = Some(Low);
        let (c, _) = run(&explicit, Some(role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(High), ..Default::default() },
        )));
        assert_eq!(c.reasoning, Some(Low), "an explicit effort wins");
    }

    #[test]
    fn a_role_window_is_applied_on_every_harness() {
        let settings = WorkOutlineSpaceSettings { worker_context_window: Some(128_000), ..Default::default() };
        let (codex, notes) = run(&worker(HarnessId::Codex), Some(settings.clone()));
        assert_eq!(codex.model_options["contextWindow"], "128000");
        assert!(notes.is_empty());
        let claude_200k = windows(HarnessId::ClaudeCode, None).iter().find(|(n, _)| *n == 200_000).unwrap().1.clone();
        let (rounded, notes) = run(&worker(HarnessId::ClaudeCode), Some(settings));
        assert_eq!(rounded.model_options["contextWindow"], serde_json::Value::from(claude_200k.clone()));
        assert!(notes.iter().any(|n| n.contains("128000") && n.contains("200000")), "{notes:?}");
        let wide = WorkOutlineSpaceSettings { worker_context_window: Some(1_000_000), ..Default::default() };
        let (claude, notes) = run(&worker(HarnessId::ClaudeCode), Some(wide));
        assert_eq!(claude.model_options["contextWindow"], "1m", "an offered window is applied as set");
        assert!(notes.is_empty());
        let between = WorkOutlineSpaceSettings { worker_context_window: Some(500_000), ..Default::default() };
        let (up, notes) = run(&worker(HarnessId::ClaudeCode), Some(between));
        assert_eq!(up.model_options["contextWindow"], "1m", "a window between offered sizes rounds up");
        assert!(notes.iter().any(|n| n.contains("500000") && n.contains("1000000")), "{notes:?}");
        let item_level = role_setting(
            LaunchRole::Worker,
            RoleModelSetting { context_window: FieldSetting::Value(64_000), ..Default::default() },
        );
        let (below, _) = run(&worker(HarnessId::ClaudeCode), Some(item_level.clone()));
        assert_eq!(below.model_options["contextWindow"], serde_json::Value::from(claude_200k), "below the smallest rounds up");
        let mut chosen = worker(HarnessId::ClaudeCode);
        chosen.config.as_mut().unwrap().model_options.insert("contextWindow".into(), "1m".into());
        assert_eq!(run(&chosen, Some(item_level.clone())).0.model_options["contextWindow"], "1m", "a chosen window wins");
        let mut named = worker(HarnessId::Codex);
        named.config.as_mut().unwrap().model_options.insert("contextWindow".into(), "500000".into());
        assert_eq!(run(&named, Some(item_level)).0.model_options["contextWindow"], "500000");
    }

    /// Every model in the catalogs a harness falls back to lists a window, the
    /// 200K launch default is among the sizes, and the default resolves to it.
    /// Codex lists windows only from the account's model metadata, so its
    /// fallback is read with a metadata cache that names every model.
    #[test]
    fn the_real_fallback_catalogs_resolve_the_200k_default_for_every_model() {
        use mast_harness::{AcpHarness, ClaudeHarness, CodexHarness, Harness};

        let home = tempfile::tempdir().unwrap();
        let codex_ids: Vec<String> =
            CodexHarness::default().fallback_models().into_iter().map(|m| m.id).collect();
        let cache = serde_json::json!({
            "models": codex_ids
                .iter()
                .map(|id| serde_json::json!({"slug": id, "context_window": 272_000, "max_context_window": 272_000}))
                .collect::<Vec<_>>()
        });
        std::fs::write(home.path().join("models_cache.json"), cache.to_string()).unwrap();
        let catalogs = [
            ("claude-code", ClaudeHarness::default().fallback_models()),
            ("codex", CodexHarness::default().with_account_home(home.path()).fallback_models()),
            ("antigravity", AcpHarness::antigravity().fallback_models()),
        ];
        for (harness, models) in catalogs {
            assert!(!models.is_empty(), "{harness} lists no models");
            for model in &models {
                let offered = offered_windows(&models, Some(&model.id));
                assert!(!offered.is_empty(), "{harness} {} lists no contextWindow option", model.id);
                assert!(
                    matches!(applied_window(mast_proto::DEFAULT_WORKER_CONTEXT_WINDOW, &offered), Window::Applied(_)),
                    "{harness} {} does not offer the default window",
                    model.id
                );
            }
        }
    }

    #[test]
    fn offered_windows_are_read_from_the_catalog_with_no_provider_list() {
        use mast_proto::{ModelOption, ModelOptionChoice};
        let choice = |id: &str, label: &str| ModelOptionChoice { id: id.into(), label: label.into() };
        let model = |id: &str, choices: Vec<ModelOptionChoice>| Model {
            id: id.into(),
            label: id.into(),
            description: None,
            reasoning_levels: Vec::new(),
            options: vec![ModelOption {
                id: "contextWindow".into(),
                label: "Context Window".into(),
                choices,
                default_choice: "default".into(),
            }],
        };
        let catalog = vec![
            model("wide", vec![choice("default", "Default"), choice("1m", "1M"), choice("200k", "200K")]),
            model("plain", Vec::new()),
        ];
        assert_eq!(
            offered_windows(&catalog, Some("wide")),
            vec![(200_000, "200k".to_string()), (1_000_000, "1m".to_string())],
            "sorted, and a non-size choice is skipped"
        );
        assert!(offered_windows(&catalog, Some("plain")).is_empty());
        assert!(offered_windows(&catalog, Some("missing")).is_empty());
        assert_eq!(offered_windows(&catalog, None).len(), 2, "no model names the first one");
        let offered = offered_windows(&catalog, Some("wide"));
        assert!(matches!(applied_window(1_000_000, &offered), Window::Applied(choice) if choice == "1m"));
        assert!(matches!(applied_window(500_000, &offered), Window::RoundedUp(1_000_000, choice) if choice == "1m"));
        assert!(matches!(applied_window(64_000, &offered), Window::RoundedUp(200_000, choice) if choice == "200k"));
        assert!(matches!(applied_window(64_000, &[]), Window::NotOffered));
    }

    #[test]
    fn a_wanted_window_above_the_largest_clamps_to_it_and_nothing_else_does() {
        let offered = vec![(200_000, "200k".to_string()), (272_000, "272000".to_string())];
        assert!(matches!(applied_window(500_000, &offered), Window::Clamped(272_000, choice) if choice == "272000"));
        assert!(matches!(applied_window(272_000, &offered), Window::Applied(_)), "the largest itself is exact, not clamped");
        assert!(!matches!(applied_window(250_000, &offered), Window::Clamped(..)));
    }

    #[test]
    fn a_wanted_window_that_is_not_offered_rounds_up_to_the_next_size() {
        let no_200k = vec![
            (128_000, "128000".to_string()),
            (272_000, "272000".to_string()),
            (500_000, "500000".to_string()),
        ];
        let default = mast_proto::DEFAULT_WORKER_CONTEXT_WINDOW;
        assert!(
            matches!(applied_window(default, &no_200k), Window::RoundedUp(272_000, choice) if choice == "272000"),
            "an unoffered default rounds up"
        );
        assert!(
            matches!(applied_window(300_000, &no_200k), Window::RoundedUp(500_000, choice) if choice == "500000"),
            "so does a size the user chose"
        );
        assert!(matches!(applied_window(64_000, &no_200k), Window::RoundedUp(128_000, _)), "below the smallest too");
    }

    #[test]
    fn an_unset_window_is_200k_on_every_harness() {
        let settings = WorkOutlineSpaceSettings::default();
        for harness in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Antigravity] {
            let offered = windows(harness, None);
            let (c, notes) = run(&worker(harness), Some(settings.clone()));
            let got = &c.model_options["contextWindow"];
            let expected = offered.iter().find(|(n, _)| *n == 200_000).unwrap().1.clone();
            assert_eq!(got, &serde_json::Value::from(expected), "{harness:?}");
            assert!(notes.iter().all(|n| !n.contains("context window")), "{harness:?}");
        }
    }

    #[test]
    fn an_antigravity_default_launch_is_held_to_200k_not_the_models_own_1m() {
        let (c, notes) = run(&worker(HarnessId::Antigravity), Some(WorkOutlineSpaceSettings::default()));
        assert_eq!(c.model_options["contextWindow"], "200000");
        assert!(notes.is_empty());
    }

    #[test]
    fn claude_codex_and_antigravity_always_take_a_window_and_an_empty_catalog_lists_none() {
        for harness in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Antigravity] {
            assert!(always_takes_a_window(harness), "{harness:?}");
        }
        assert!(!always_takes_a_window(HarnessId::Mock));
        assert!(!lists_a_window(&[]));
    }

    #[test]
    fn a_window_above_the_model_maximum_is_clamped_with_a_note() {
        let settings = WorkOutlineSpaceSettings { worker_context_window: Some(500_000), ..Default::default() };
        let (c, notes) = run(&worker(HarnessId::Codex), Some(settings));
        assert_eq!(c.model_options["contextWindow"], "272000", "the largest the model offers");
        assert_eq!(notes.iter().filter(|n| n.contains("context window 500000")).count(), 1);
    }

    #[test]
    fn an_unlisted_harness_uses_the_generic_window_path() {
        let settings = snapshot(WorkOutlineSpaceSettings { worker_context_window: Some(300_000), ..Default::default() });
        let fake = |harness: HarnessId, _: Option<&str>| match harness {
            HarnessId::Mock => vec![(100_000, "small".to_string()), (250_000, "mid".to_string())],
            _ => Vec::new(),
        };
        let (p, notes) = with_role_defaults(&worker(HarnessId::Mock), HarnessId::Mock, "c", Some(&settings), None, false, &levels, &fake);
        assert_eq!(p.config.unwrap().model_options["contextWindow"], "mid", "the choice id the catalog lists is stored");
        assert_eq!(notes.iter().filter(|n| n.contains("context window")).count(), 1);
        let (p, notes) = with_role_defaults(&worker(HarnessId::Mock), HarnessId::Mock, "c", Some(&settings), None, false, &levels, &|_, _| Vec::new());
        assert!(!p.config.unwrap().model_options.contains_key("contextWindow"));
        assert!(notes.iter().any(|n| n.contains("stays at the harness default") && n.contains("context window")));
    }

    #[test]
    fn the_window_block_names_no_provider() {
        let source = include_str!("model_defaults.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let start = production.find("if let (Some(wanted), Some(role)) = (window_default, role)").unwrap();
        let block = &production[start..];
        for provider in ["HarnessId::Codex", "HarnessId::ClaudeCode", "HarnessId::Cursor", "HarnessId::Antigravity"] {
            assert!(!block.contains(provider), "the window block names {provider}");
        }
    }

    #[test]
    fn a_successor_inherits_the_stored_window_on_every_harness() {
        let settings = snapshot(WorkOutlineSpaceSettings { worker_context_window: Some(64_000), ..Default::default() });
        for harness in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Antigravity] {
            let mut stored = config(harness);
            stored.model_options.insert("contextWindow".into(), "1m".into());
            let (p, notes) =
                with_role_defaults(&worker(harness), harness, "c", Some(&settings), Some(&stored), true, &levels, &windows);
            assert_eq!(p.config.unwrap().model_options["contextWindow"], "1m", "{harness:?}");
            assert!(notes.is_empty(), "{harness:?}");
        }
    }

    #[test]
    fn a_harness_with_no_window_option_starts_without_one_and_says_so() {
        let settings = WorkOutlineSpaceSettings { worker_context_window: Some(200_000), ..Default::default() };
        let (c, notes) = run(&worker(HarnessId::Mock), Some(settings));
        assert!(!c.model_options.contains_key("contextWindow"));
        assert!(notes.iter().any(|n| n.contains("context window") && n.contains("stays at the harness default")));
    }

    #[test]
    fn a_default_for_another_harness_is_noted_and_not_applied() {
        let settings = role_setting(
            LaunchRole::Worker,
            RoleModelSetting {
                model: FieldSetting::Value(StandingRoleModel { harness: "codex".into(), model: Some("gpt-x".into()) }),
                ..Default::default()
            },
        );
        let (c, notes) = run(&worker(HarnessId::ClaudeCode), Some(settings));
        assert_eq!(c.model.as_deref(), Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL));
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn a_retry_reuses_the_stored_config_and_resolves_nothing() {
        let mut stored = config(HarnessId::Codex);
        stored.model = Some("gpt-first".into());
        stored.reasoning = Some(High);
        stored.model_options.insert("contextWindow".into(), "128000".into());
        let settings = snapshot(WorkOutlineSpaceSettings {
            worker_context_window: Some(1_000_000),
            ..role_setting(
                LaunchRole::Worker,
                RoleModelSetting { effort: FieldSetting::Value(Low), ..Default::default() },
            )
        });
        let (p, notes) = with_role_defaults(
            &worker(HarnessId::Codex), HarnessId::Codex, "chat", Some(&settings), Some(&stored), false, &levels, &windows,
        );
        let c = p.config.unwrap();
        assert_eq!((c.model.as_deref(), c.reasoning), (Some("gpt-first"), Some(High)));
        assert_eq!(c.model_options["contextWindow"], "128000");
        assert!(notes.is_empty());
        // A config stored for another harness is not reused.
        let (p, _) = with_role_defaults(
            &worker(HarnessId::ClaudeCode), HarnessId::ClaudeCode, "chat", Some(&settings), Some(&stored), false, &levels, &windows,
        );
        assert_eq!(p.config.unwrap().reasoning, Some(Low));
    }

    #[test]
    fn a_coordinator_hand_off_successor_resolves_coordinator_defaults_and_a_standing_role_keeps_its_own() {
        assert_eq!(orchestrator_successor_role(false), Some(LaunchRole::Coordinator));
        assert_eq!(orchestrator_successor_role(true), None, "a Manager or Lead successor is not a coordinator");

        let mut settings = role_setting(
            LaunchRole::Coordinator,
            RoleModelSetting { model: model("claude-coordinator"), ..Default::default() },
        );
        settings.role_model_defaults.set(LaunchRole::Manager, RoleModelSetting { model: model("claude-manager"), ..Default::default() });
        settings.role_model_defaults.set(LaunchRole::Lead, RoleModelSetting { model: model("claude-lead"), ..Default::default() });
        let snapshot = snapshot(settings);
        let fill = |p: &CreateChatForWorkItemParams| {
            with_role_defaults(p, HarnessId::ClaudeCode, "c", Some(&snapshot), None, true, &levels, &windows).0.config.unwrap().model
        };

        let mut coordinator = params(Some(config(HarnessId::ClaudeCode)));
        coordinator.launch_role = orchestrator_successor_role(false);
        assert_eq!(fill(&coordinator).as_deref(), Some("claude-coordinator"));
        coordinator.parent_chat_id = Some("parent".into());
        assert_eq!(fill(&coordinator).as_deref(), Some("claude-coordinator"), "a parent does not make it a worker");
        let mut kept = coordinator.clone();
        kept.config.as_mut().unwrap().model = Some("claude-own".into());
        assert_eq!(fill(&kept).as_deref(), Some("claude-own"), "only an empty model is filled");

        for (kind, expected) in [(StandingRoleKind::Manager, "claude-manager"), (StandingRoleKind::Lead, "claude-lead")] {
            let mut successor = params(Some(config(HarnessId::ClaudeCode)));
            successor.standing_role = Some(kind);
            successor.launch_role = orchestrator_successor_role(true);
            assert_eq!(fill(&successor).as_deref(), Some(expected), "{kind:?} keeps its own role");
        }

        let mut worker = worker(HarnessId::ClaudeCode);
        worker.launch_role = None;
        assert_eq!(
            with_role_defaults(&worker, HarnessId::ClaudeCode, "c", Some(&snapshot), None, false, &levels, &windows).0.config.unwrap().model.as_deref(),
            Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL),
            "a chat merely started with a parent stays a worker"
        );
    }

    #[test]
    fn a_launch_without_a_config_runs_on_its_role_defaults_harness_when_the_host_offers_it() {
        let codex_reviewer = role_setting(
            LaunchRole::Reviewer,
            RoleModelSetting {
                model: FieldSetting::Value(StandingRoleModel { harness: "codex".into(), model: Some("gpt-6.2-sol".into()) }),
                ..Default::default()
            },
        );
        let mut reviewer = params(None);
        reviewer.parent_chat_id = Some("manager".into());
        reviewer.launch_role = Some(LaunchRole::Reviewer);
        let (c, notes) = run(&reviewer, Some(codex_reviewer.clone()));
        assert_eq!((c.harness, c.model.as_deref()), (HarnessId::Codex, Some("gpt-6.2-sol")));
        assert!(notes.iter().all(|n| n.contains("context window")), "{notes:?}");

        // A harness this host lacks leaves the host default, with the note.
        let antigravity = role_setting(
            LaunchRole::Reviewer,
            RoleModelSetting {
                model: FieldSetting::Value(StandingRoleModel { harness: "antigravity".into(), model: Some("g".into()) }),
                ..Default::default()
            },
        );
        let (c, notes) = run(&reviewer, Some(antigravity));
        assert_eq!(c.harness, HarnessId::ClaudeCode);
        assert_eq!(notes.len(), 1);

        // A retry reuses the stored harness, whatever the default says now.
        let mut stored = config(HarnessId::Codex);
        stored.model = Some("gpt-first".into());
        let snapshot = snapshot(WorkOutlineSpaceSettings::default());
        let (p, _) = with_role_defaults(&reviewer, HarnessId::ClaudeCode, "c", Some(&snapshot), Some(&stored), false, &levels, &windows);
        let c = p.config.unwrap();
        assert_eq!((c.harness, c.model.as_deref()), (HarnessId::Codex, Some("gpt-first")));

        // An explicit config keeps its harness.
        let mut explicit = reviewer.clone();
        explicit.config = Some(config(HarnessId::ClaudeCode));
        assert_eq!(run(&explicit, Some(codex_reviewer)).0.harness, HarnessId::ClaudeCode);
    }

    #[test]
    fn a_coordinator_with_a_parent_keeps_the_worker_space_default() {
        let settings = WorkOutlineSpaceSettings { worker_default_model: Some("claude-haiku-5-5".into()), ..Default::default() };
        let mut coordinator = params(Some(config(HarnessId::ClaudeCode)));
        coordinator.launch_role = Some(LaunchRole::Coordinator);
        coordinator.parent_chat_id = Some("parent".into());
        let snapshot = snapshot(settings);
        let fill = |p: &CreateChatForWorkItemParams| {
            with_role_defaults(p, HarnessId::ClaudeCode, "c", Some(&snapshot), None, true, &levels, &windows).0.config.unwrap().model
        };
        assert_eq!(fill(&coordinator).as_deref(), Some("claude-haiku-5-5"));
        coordinator.parent_chat_id = None;
        assert_eq!(fill(&coordinator).as_deref(), Some("claude-opus-5-5"), "without a parent it never launched as a worker");
    }

    #[test]
    fn the_successor_chain_follows_each_hand_off_and_stops_on_a_loop() {
        let chat = |id: &str, from: Option<&str>| (id.to_owned(), from.map(str::to_owned));
        let chats = vec![chat("a", None), chat("b", Some("a")), chat("c", Some("b"))];
        assert_eq!(successor_chain(&chats, "a"), vec!["b".to_owned(), "c".to_owned()]);
        assert!(successor_chain(&chats, "c").is_empty());
        let looped = vec![chat("x", Some("y")), chat("y", Some("x"))];
        assert_eq!(successor_chain(&looped, "x").len(), 2);
    }

    /// A worker launch that arrives without the work-outline snapshot (an
    /// automatic hand-off) or without a role still starts on the worker
    /// model, never on the harness default a user chat gets.
    #[test]
    fn a_worker_without_a_snapshot_or_a_role_still_starts_on_the_worker_model() {
        for successor in [false, true] {
            for role in [None, Some(LaunchRole::Worker), Some(LaunchRole::Unknown)] {
                let mut p = worker(HarnessId::ClaudeCode);
                p.launch_role = role;
                let (p, _) = with_role_defaults(&p, HarnessId::ClaudeCode, "c", None, None, successor, &levels, &windows);
                assert_eq!(
                    p.config.unwrap().model.as_deref(),
                    Some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL),
                    "successor {successor}, role {role:?}"
                );
            }
        }
        // A chat the user starts (no parent) keeps the harness default.
        let (p, _) = with_role_defaults(&params(Some(config(HarnessId::ClaudeCode))), HarnessId::ClaudeCode, "c", None, None, false, &levels, &windows);
        assert_eq!(p.config.unwrap().model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn a_hand_off_successor_only_fills_its_model() {
        let settings = role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(High), ..Default::default() },
        );
        let snapshot = snapshot(settings);
        let (p, _) = with_role_defaults(&worker(HarnessId::Codex), HarnessId::Codex, "c", Some(&snapshot), None, true, &levels, &windows);
        assert_eq!(p.config.unwrap().reasoning, None);
    }
}
