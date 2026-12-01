//! What a Start Chat dialog's agent picker starts from: the role's resolved
//! default (item override, project default, Space default) instead of the
//! composer's last pick, and the line that says where it came from.
//!
//! The harness, model and effort are seeded, and so is the context window on
//! a Codex launch: the engine applies a resolved window only there. The window
//! lives in the launcher alone (see `Pickers::seed_resolved`); a prefill must
//! never become the composer's next-chat default.

use mast_proto::{
    ExplicitChoice, FieldSource, HarnessId, LaunchRole, ReasoningLevel, ResolvedModelSetting,
    StandingRoleKind, WorkOutlineSnapshot, resolve,
};

use crate::manager_models::harness_of;
pub(super) use crate::settings::composer::ChangedPicks;

/// The picks a dialog was seeded with and the text that names their source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Prefill {
    pub(super) harness: Option<HarnessId>,
    pub(super) model: Option<String>,
    pub(super) reasoning: Option<ReasoningLevel>,
    /// The resolved window in tokens, only for a Codex launch.
    pub(super) window: Option<u64>,
    /// "from project default", or one phrase per field when they differ.
    pub(super) label: String,
    /// The launcher's harness and model right after seeding. A prefill that
    /// carries only an effort leaves these to the composer's own picks, and a
    /// change to them still counts: they are always compared to these.
    initial_harness: Option<HarnessId>,
    initial_model: Option<String>,
}

/// What a start hands to the composer's sticky picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Adoption {
    /// The picks are still the seeded ones: nothing is adopted.
    Nothing,
    /// A dialog that was not prefilled: everything the launcher picked.
    Everything,
    /// Only the fields the user changed.
    Changed(ChangedPicks),
}

/// The role a start plays: a standing role's own, else a worker's.
pub(super) fn launch_role(standing_role: Option<StandingRoleKind>) -> LaunchRole {
    standing_role.map_or(LaunchRole::Worker, LaunchRole::of_standing_role)
}

fn source_phrase(source: &FieldSource) -> Option<&'static str> {
    match source {
        FieldSource::Item { .. } => Some("item override"),
        FieldSource::Project { .. } => Some("project default"),
        FieldSource::Space => Some("Space default"),
        // Never seeded: the launch path chooses.
        FieldSource::ExperimentPin
        | FieldSource::Explicit
        | FieldSource::Auto
        | FieldSource::BuiltIn => None,
    }
}

/// Where the seeded picks came from. The window is named only when it is
/// seeded (Codex); otherwise a configured one gets the "not prefilled" note.
fn label_of(resolved: &ResolvedModelSetting, window_seeded: bool) -> String {
    let named = |present: bool, source: &FieldSource| source_phrase(source).filter(|_| present);
    let window = named(window_seeded && resolved.context_window.value.is_some(), &resolved.context_window.source);
    let fields = [
        ("model", named(resolved.model.value.is_some(), &resolved.model.source)),
        ("effort", named(resolved.effort.value.is_some(), &resolved.effort.source)),
        ("context window", window),
    ]
    .into_iter()
    .filter_map(|(field, source)| source.map(|source| (field, source)))
    .collect::<Vec<_>>();
    let mut label = match fields.as_slice() {
        [] => return "Built-in default".to_owned(),
        [(field, source)] => format!("{field} from {source}"),
        [(_, first), rest @ ..] if rest.iter().all(|(_, source)| source == first) => format!("from {first}"),
        _ => fields
            .iter()
            .map(|(field, source)| format!("{field} from {source}"))
            .collect::<Vec<_>>()
            .join(" · "),
    };
    // The built-in 200K window is dropped silently off Codex, so only a window
    // somebody configured notes it.
    if !window_seeded
        && resolved.context_window.value.is_some()
        && source_phrase(&resolved.context_window.source).is_some()
    {
        label.push_str(" · context window not prefilled (Codex only)");
    }
    label
}

/// The resolved defaults to seed, or `None` when nothing is set for the role.
pub(super) fn plan(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    standing_role: Option<StandingRoleKind>,
) -> Option<Prefill> {
    let resolved = resolve(snapshot, item_id, launch_role(standing_role), &ExplicitChoice::default());
    let model = resolved.model.value.as_ref();
    let harness = model.and_then(|model| harness_of(&model.harness));
    let reasoning = resolved.effort.value;
    if harness.is_none() && reasoning.is_none() {
        return None;
    }
    let window = (harness == Some(HarnessId::Codex))
        .then(|| source_phrase(&resolved.context_window.source).and(resolved.context_window.value))
        .flatten();
    let model = model.and_then(|model| model.model.clone());
    Some(Prefill {
        harness,
        initial_harness: harness,
        initial_model: model.clone(),
        model,
        reasoning,
        window,
        label: label_of(&resolved, window.is_some()),
    })
}

impl Prefill {
    /// Record the launcher's picks right after seeding it. The effort is the
    /// one the launcher kept, which can differ from the resolved one when the
    /// model's ladder does not list it; the harness and model are the
    /// launcher's own, whether seeded or the composer's.
    pub(super) fn record_initial(
        &mut self,
        harness: Option<HarnessId>,
        model: Option<String>,
        reasoning: Option<ReasoningLevel>,
    ) {
        self.initial_harness = harness;
        self.initial_model = model;
        if self.reasoning.is_some() {
            self.reasoning = reasoning;
        }
    }

    fn agent_changed(&self, harness: Option<HarnessId>, model: Option<&str>) -> bool {
        harness != self.initial_harness || model != self.initial_model.as_deref()
    }

    /// Whether the dialog's picks are still the seeded ones: the harness and
    /// model always, the effort and window only when they were seeded.
    pub(super) fn unchanged(
        &self,
        harness: Option<HarnessId>,
        model: Option<&str>,
        reasoning: Option<ReasoningLevel>,
        window: Option<u64>,
    ) -> bool {
        !self.agent_changed(harness, model)
            && self.reasoning.is_none_or(|seeded| reasoning == Some(seeded))
            && self.window.is_none_or(|seeded| window == Some(seeded))
    }

    /// What a start adopts into the composer's sticky picks.
    pub(super) fn adoption(
        &self,
        harness: Option<HarnessId>,
        model: Option<&str>,
        reasoning: Option<ReasoningLevel>,
        window: Option<u64>,
    ) -> Adoption {
        if self.unchanged(harness, model, reasoning, window) {
            return Adoption::Nothing;
        }
        Adoption::Changed(ChangedPicks {
            agent: self.agent_changed(harness, model),
            effort: self.reasoning.is_none_or(|seeded| reasoning != Some(seeded)),
            window: self.window.is_none_or(|seeded| window != Some(seeded)),
        })
    }
}

#[cfg(test)]
mod tests {
    use mast_proto::{FieldSetting, RoleModelSetting, StandingRoleModel};

    use super::*;
    use crate::work_outline::store::fixture_ids::*;
    use crate::work_outline::store::fixture_snapshot;

    fn model(name: &str) -> FieldSetting<StandingRoleModel> {
        FieldSetting::Value(StandingRoleModel { harness: "claude-code".into(), model: Some(name.into()) })
    }

    fn codex_model(name: &str) -> FieldSetting<StandingRoleModel> {
        FieldSetting::Value(StandingRoleModel { harness: "codex".into(), model: Some(name.into()) })
    }

    fn snapshot_with(setting: RoleModelSetting) -> WorkOutlineSnapshot {
        let mut snapshot = fixture_snapshot("s1");
        snapshot.space_settings.role_model_defaults.set(LaunchRole::Worker, setting);
        snapshot
    }

    #[test]
    fn nothing_set_seeds_nothing() {
        let snapshot = fixture_snapshot("s1");
        assert_eq!(plan(&snapshot, LAUNCH, None), None);
    }

    #[test]
    fn start_chat_seeds_the_picker_from_resolve_and_labels_one_shared_source() {
        let snapshot = snapshot_with(RoleModelSetting {
            model: model("claude-sonnet-5-5"),
            effort: FieldSetting::Value(ReasoningLevel::High),
            ..Default::default()
        });
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        assert_eq!(prefill.harness, Some(HarnessId::ClaudeCode));
        assert_eq!(prefill.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(prefill.reasoning, Some(ReasoningLevel::High));
        assert_eq!(prefill.label, "from Space default");
    }

    #[test]
    fn mixed_sources_are_named_per_field() {
        let mut snapshot = snapshot_with(RoleModelSetting { model: model("claude-sonnet-5-5"), ..Default::default() });
        let item = snapshot.items.iter_mut().find(|item| item.id == LAUNCH).expect("fixture item");
        item.model_defaults.set(
            LaunchRole::Worker,
            RoleModelSetting { effort: FieldSetting::Value(ReasoningLevel::Low), ..Default::default() },
        );
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        assert_eq!(prefill.label, "model from Space default · effort from item override");
    }

    #[test]
    fn a_claude_window_is_noted_and_a_codex_window_is_carried() {
        let mut claude = snapshot_with(RoleModelSetting { model: model("claude-sonnet-5-5"), ..Default::default() });
        let item = claude.items.iter_mut().find(|item| item.id == LAUNCH).expect("fixture item");
        item.model_defaults.set(
            LaunchRole::Worker,
            RoleModelSetting { context_window: FieldSetting::Value(200_000), ..Default::default() },
        );
        let prefill = plan(&claude, LAUNCH, None).expect("seeded");
        assert_eq!(prefill.window, None);
        assert!(prefill.label.ends_with("context window not prefilled (Codex only)"), "{}", prefill.label);

        let space_window = snapshot_with(RoleModelSetting {
            model: model("claude-sonnet-5-5"),
            context_window: FieldSetting::Value(200_000),
            ..Default::default()
        });
        let prefill = plan(&space_window, LAUNCH, None).expect("seeded");
        assert_eq!(
            prefill.label,
            "model from Space default · context window not prefilled (Codex only)",
            "a window set on the Space is noted like any other"
        );

        let built_in = snapshot_with(RoleModelSetting { model: model("claude-sonnet-5-5"), ..Default::default() });
        let prefill = plan(&built_in, LAUNCH, None).expect("seeded");
        assert_eq!(prefill.label, "model from Space default", "the built-in 200K is not noted");

        let codex = snapshot_with(RoleModelSetting {
            model: codex_model("gpt-5.4"),
            effort: FieldSetting::Value(ReasoningLevel::High),
            context_window: FieldSetting::Value(500_000),
            ..Default::default()
        });
        let prefill = plan(&codex, LAUNCH, None).expect("seeded");
        assert_eq!(prefill.harness, Some(HarnessId::Codex));
        assert_eq!(prefill.window, Some(500_000));
        assert_eq!(prefill.label, "from Space default");
    }

    #[test]
    fn a_codex_windows_source_joins_the_per_field_label() {
        let mut snapshot = snapshot_with(RoleModelSetting { model: codex_model("gpt-5.4"), ..Default::default() });
        let item = snapshot.items.iter_mut().find(|item| item.id == LAUNCH).expect("fixture item");
        item.model_defaults.set(
            LaunchRole::Worker,
            RoleModelSetting { context_window: FieldSetting::Value(272_000), ..Default::default() },
        );
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        assert_eq!(prefill.window, Some(272_000));
        assert_eq!(prefill.label, "model from Space default · context window from item override");
    }

    #[test]
    fn auto_is_not_seeded() {
        let snapshot = snapshot_with(RoleModelSetting { model: FieldSetting::Auto, ..Default::default() });
        assert_eq!(plan(&snapshot, LAUNCH, None), None);
    }

    #[test]
    fn a_standing_role_start_resolves_its_own_role() {
        assert_eq!(launch_role(None), LaunchRole::Worker);
        assert_eq!(launch_role(Some(StandingRoleKind::Manager)), LaunchRole::Manager);
        assert_eq!(launch_role(Some(StandingRoleKind::Lead)), LaunchRole::Lead);
    }

    #[test]
    fn changing_a_pick_means_the_prefill_no_longer_applies() {
        let snapshot = snapshot_with(RoleModelSetting {
            model: model("claude-sonnet-5-5"),
            effort: FieldSetting::Value(ReasoningLevel::High),
            ..Default::default()
        });
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        let (harness, model_id) = (Some(HarnessId::ClaudeCode), Some("claude-sonnet-5-5"));
        assert!(prefill.unchanged(harness, model_id, Some(ReasoningLevel::High), None));
        assert!(!prefill.unchanged(harness, model_id, Some(ReasoningLevel::Low), None));
        assert!(!prefill.unchanged(harness, Some("claude-opus-5-5"), Some(ReasoningLevel::High), None));
        assert!(!prefill.unchanged(Some(HarnessId::Codex), model_id, Some(ReasoningLevel::High), None));
    }

    #[test]
    fn changing_the_seeded_window_means_the_prefill_no_longer_applies() {
        let snapshot = snapshot_with(RoleModelSetting {
            model: codex_model("gpt-5.4"),
            context_window: FieldSetting::Value(500_000),
            ..Default::default()
        });
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        let (harness, model_id) = (Some(HarnessId::Codex), Some("gpt-5.4"));
        assert!(prefill.unchanged(harness, model_id, None, Some(500_000)));
        assert!(!prefill.unchanged(harness, model_id, None, Some(250_000)));
        assert!(!prefill.unchanged(harness, model_id, None, None));
    }

    #[test]
    fn an_effort_only_prefill_still_notices_a_harness_or_model_change() {
        let snapshot = snapshot_with(RoleModelSetting {
            effort: FieldSetting::Value(ReasoningLevel::High),
            ..Default::default()
        });
        let mut prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        assert_eq!((prefill.harness, prefill.model.clone()), (None, None), "the prefill names no agent");
        prefill.record_initial(Some(HarnessId::ClaudeCode), Some("opus".into()), Some(ReasoningLevel::High));
        let high = Some(ReasoningLevel::High);
        assert!(prefill.unchanged(Some(HarnessId::ClaudeCode), Some("opus"), high, None));
        assert!(!prefill.unchanged(Some(HarnessId::ClaudeCode), Some("sonnet"), high, None), "a model change");
        assert!(!prefill.unchanged(Some(HarnessId::Codex), Some("opus"), high, None), "a harness change");
        assert!(!prefill.unchanged(Some(HarnessId::ClaudeCode), Some("opus"), Some(ReasoningLevel::Low), None));
    }

    #[test]
    fn an_effort_the_launcher_clamped_counts_as_the_seeded_one() {
        let snapshot = snapshot_with(RoleModelSetting {
            model: model("claude-sonnet-5-5"),
            effort: FieldSetting::Value(ReasoningLevel::XHigh),
            ..Default::default()
        });
        let mut prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        let (harness, model_id) = (Some(HarnessId::ClaudeCode), Some("claude-sonnet-5-5"));
        prefill.record_initial(harness, model_id.map(str::to_owned), Some(ReasoningLevel::High));
        assert!(prefill.unchanged(harness, model_id, Some(ReasoningLevel::High), None));
        assert!(!prefill.unchanged(harness, model_id, Some(ReasoningLevel::XHigh), None));
    }

    #[test]
    fn a_start_adopts_nothing_while_seeded_and_only_the_changed_fields_after() {
        let snapshot = snapshot_with(RoleModelSetting {
            model: model("claude-sonnet-5-5"),
            effort: FieldSetting::Value(ReasoningLevel::High),
            ..Default::default()
        });
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        let (harness, model_id) = (Some(HarnessId::ClaudeCode), Some("claude-sonnet-5-5"));
        let high = Some(ReasoningLevel::High);
        assert_eq!(prefill.adoption(harness, model_id, high, None), Adoption::Nothing);

        let Adoption::Changed(effort) = prefill.adoption(harness, model_id, Some(ReasoningLevel::Low), None) else {
            panic!("a changed effort is adopted");
        };
        assert!(effort.effort && !effort.agent, "{effort:?}");

        let Adoption::Changed(agent) = prefill.adoption(harness, Some("claude-opus-5-5"), high, None) else {
            panic!("a changed model is adopted");
        };
        assert!(agent.agent && !agent.effort, "{agent:?}");
    }
}
