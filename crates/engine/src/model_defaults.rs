//! The model, reasoning effort and context window a launch starts with, from
//! the per-role defaults on the item tree and the Space (see
//! `mast_proto::model_defaults` for the precedence). One function serves every
//! launch path that has a work-item snapshot; a launch with nothing configured
//! comes out as it did before role defaults existed, except that a Claude
//! launch starts at [`CLAUDE_DEFAULT_CONTEXT_WINDOW`]. A configured window
//! applies on every harness: Claude lowers an unoffered default to the nearest
//! offered one below it, and an explicit window is kept as named.

use mast_proto::work_outline::WorkOutlineSnapshot;
use mast_proto::{
    ChatConfig, CreateChatForWorkItemParams, ExplicitChoice, HarnessId, LaunchRole, ReasoningLevel, SandboxLevel,
    StandingRoleModel, resolve_layers,
};

const CONTEXT_WINDOW_OPTION: &str = "contextWindow";
/// A Claude work-item launch with no window of its own runs at this one, so it
/// compacts and hands off well before the 1M window it would otherwise inherit.
/// 200K rather than 250K: it needs no `[1m]` suffix, so no request is billed at
/// the long-context rate and the chat's subagents inherit 200K, not 1M. Chosen
/// after the Nov 29–30 2026 token spike (plan artifact
/// f83291625e62efb0613c4ca8352ea0c9). Override per launch with `contextWindow`.
const CLAUDE_DEFAULT_CONTEXT_WINDOW: &str = "200k";

/// The windows Claude Code offers, as (tokens, option text).
const CLAUDE_WINDOWS: [(u64, &str); 2] = [(200_000, "200k"), (1_000_000, "1m")];

/// The Claude window for a resolved default of `tokens`: the largest offered
/// one at or below it, or the default 200K when it is smaller than all of
/// them. The flag says it was lowered. An explicit window a launch names is
/// never passed through here.
fn claude_window(tokens: u64) -> (&'static str, bool) {
    let offered = CLAUDE_WINDOWS.iter().rev().find(|(size, _)| *size <= tokens);
    match offered {
        Some((size, text)) => (text, *size != tokens),
        None => (CLAUDE_DEFAULT_CONTEXT_WINDOW, true),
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

/// What a harness supports: its reasoning levels, or `None` when it is not
/// registered on this host.
pub(crate) type HarnessLevels<'a> = &'a dyn Fn(HarnessId) -> Option<Vec<ReasoningLevel>>;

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

/// `p` with its config filled from the launch's role defaults, and the notes
/// that say what the host changed to fit the harness.
///
/// A retry (`stored` is the config the first attempt stored, same harness)
/// reuses that config and resolves nothing, so the chat row and its first turn
/// never differ after a default changes in between. A hand-off successor
/// (`successor`) keeps its frozen intent: only its empty model is filled. With
/// no `snapshot` (an automatic hand-off, which froze its model into its
/// durable intent) no role default applies.
pub(crate) fn with_role_defaults(
    p: &CreateChatForWorkItemParams,
    default_harness: HarnessId,
    chat_id: &str,
    snapshot: Option<&WorkOutlineSnapshot>,
    stored: Option<&ChatConfig>,
    successor: bool,
    levels_of: HarnessLevels<'_>,
) -> (CreateChatForWorkItemParams, Vec<String>) {
    let mut p = p.clone();
    let mut notes = Vec::new();
    let role = launch_role(&p);
    // A launch that names no config runs on the harness its retry stored, else
    // on the harness of its resolved role default when this host offers it,
    // else on the host's default harness.
    let unconfigured_harness = match (stored, role, snapshot) {
        _ if p.config.is_some() => default_harness,
        (Some(stored), _, _) => stored.harness,
        (None, Some(role), Some(snapshot)) => resolve_layers(
            &role_layers(snapshot, &p.work_item_id, role, p.parent_chat_id.is_some()),
            &ExplicitChoice::default(),
        )
        .model
        .value
        .as_ref()
        .and_then(harness_of)
        .filter(|harness| levels_of(*harness).is_some())
        .unwrap_or(default_harness),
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
                match (resolved.context_window.value, config.harness) {
                    (Some(tokens), HarnessId::ClaudeCode) => {
                        let (window, lowered) = claude_window(tokens);
                        if lowered {
                            notes.push(format!(
                                "The {} default context window {tokens} is not offered on Claude Code; started at {window}.",
                                role.as_str()
                            ));
                        }
                        config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), window.into());
                    }
                    (Some(tokens), _) => {
                        config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), tokens.to_string().into());
                    }
                    (None, HarnessId::ClaudeCode) => {
                        config.model_options.insert(CONTEXT_WINDOW_OPTION.into(), CLAUDE_DEFAULT_CONTEXT_WINDOW.into());
                    }
                    (None, _) => {}
                }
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
    let built_in = snapshot.is_some() && worker_like;
    if config.fill_role_default_model(built_in.then_some(mast_proto::DEFAULT_WORKER_CLAUDE_MODEL)) {
        tracing::debug!(chat = %chat_id, "work item launch had no model; filled in the role default");
    }
    p.config = Some(config);
    (p, notes)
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

    fn run(
        p: &CreateChatForWorkItemParams,
        settings: Option<WorkOutlineSpaceSettings>,
    ) -> (ChatConfig, Vec<String>) {
        let snapshot = settings.map(snapshot);
        let (p, notes) = with_role_defaults(p, HarnessId::ClaudeCode, "chat", snapshot.as_ref(), None, false, &levels);
        (p.config.unwrap(), notes)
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
        // With no snapshot no role default applies; a Claude Code launch still
        // carries the harness's built-in model, as it did before role defaults.
        assert_eq!(run(&reviewer, None).0.model.as_deref(), Some("claude-opus-5-5"), "no snapshot, no role defaults");
    }

    #[test]
    fn an_unsupported_effort_is_lowered_and_noted_and_an_unlisted_one_dropped() {
        let settings = role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(ReasoningLevel::Ultra), ..Default::default() },
        );
        let (c, notes) = run(&worker(HarnessId::Codex), Some(settings.clone()));
        assert_eq!(c.reasoning, Some(High));
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("Ultra") && notes[0].contains("High"), "{notes:?}");
        let (supported, notes) = run(&worker(HarnessId::ClaudeCode), Some(role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(Medium), ..Default::default() },
        )));
        assert_eq!(supported.reasoning, Some(Medium));
        assert!(notes.is_empty());
        let (c, notes) = run(&worker(HarnessId::Mock), Some(settings));
        assert_eq!(c.reasoning, None);
        assert_eq!(notes.len(), 1);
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
        let (claude, notes) = run(&worker(HarnessId::ClaudeCode), Some(settings));
        assert_eq!(claude.model_options["contextWindow"], "200k", "below the smallest offered window it starts at 200k");
        assert_eq!(notes.len(), 1, "a lowered window is noted");
        let wide = WorkOutlineSpaceSettings { worker_context_window: Some(1_000_000), ..Default::default() };
        let (claude, notes) = run(&worker(HarnessId::ClaudeCode), Some(wide));
        assert_eq!(claude.model_options["contextWindow"], "1m", "an offered window is applied as set");
        assert!(notes.is_empty());
        let between = WorkOutlineSpaceSettings { worker_context_window: Some(500_000), ..Default::default() };
        let (claude, notes) = run(&worker(HarnessId::ClaudeCode), Some(between));
        assert_eq!(claude.model_options["contextWindow"], "200k", "an unoffered window is lowered to the one below");
        assert_eq!(notes.len(), 1);
        let item_level = role_setting(
            LaunchRole::Worker,
            RoleModelSetting { context_window: FieldSetting::Value(64_000), ..Default::default() },
        );
        let (claude, _) = run(&worker(HarnessId::ClaudeCode), Some(item_level.clone()));
        assert_eq!(claude.model_options["contextWindow"], "200k");
        let mut chosen = worker(HarnessId::ClaudeCode);
        chosen.config.as_mut().unwrap().model_options.insert("contextWindow".into(), "1m".into());
        assert_eq!(run(&chosen, Some(item_level.clone())).0.model_options["contextWindow"], "1m", "a chosen window wins");
        let mut named = worker(HarnessId::Codex);
        named.config.as_mut().unwrap().model_options.insert("contextWindow".into(), "500000".into());
        assert_eq!(run(&named, Some(item_level)).0.model_options["contextWindow"], "500000");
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
            worker_context_window: Some(64_000),
            ..role_setting(
                LaunchRole::Worker,
                RoleModelSetting { effort: FieldSetting::Value(Low), ..Default::default() },
            )
        });
        let (p, notes) = with_role_defaults(
            &worker(HarnessId::Codex), HarnessId::Codex, "chat", Some(&settings), Some(&stored), false, &levels,
        );
        let c = p.config.unwrap();
        assert_eq!((c.model.as_deref(), c.reasoning), (Some("gpt-first"), Some(High)));
        assert_eq!(c.model_options["contextWindow"], "128000");
        assert!(notes.is_empty());
        // A config stored for another harness is not reused.
        let (p, _) = with_role_defaults(
            &worker(HarnessId::ClaudeCode), HarnessId::ClaudeCode, "chat", Some(&settings), Some(&stored), false, &levels,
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
            with_role_defaults(p, HarnessId::ClaudeCode, "c", Some(&snapshot), None, true, &levels).0.config.unwrap().model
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
            with_role_defaults(&worker, HarnessId::ClaudeCode, "c", Some(&snapshot), None, false, &levels).0.config.unwrap().model.as_deref(),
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
        assert!(notes.is_empty(), "{notes:?}");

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
        let (p, _) = with_role_defaults(&reviewer, HarnessId::ClaudeCode, "c", Some(&snapshot), Some(&stored), false, &levels);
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
            with_role_defaults(p, HarnessId::ClaudeCode, "c", Some(&snapshot), None, true, &levels).0.config.unwrap().model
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

    #[test]
    fn a_hand_off_successor_only_fills_its_model() {
        let settings = role_setting(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(High), ..Default::default() },
        );
        let snapshot = snapshot(settings);
        let (p, _) = with_role_defaults(&worker(HarnessId::Codex), HarnessId::Codex, "c", Some(&snapshot), None, true, &levels);
        assert_eq!(p.config.unwrap().reasoning, None);
    }
}
