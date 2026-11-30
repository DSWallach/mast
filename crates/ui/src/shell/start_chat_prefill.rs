//! What a Start Chat dialog's agent picker starts from: the role's resolved
//! default (item override, project default, Space default) instead of the
//! composer's last pick, and the line that says where it came from.
//!
//! Only the harness, model and effort are seeded. The context window is not:
//! a window pick is remembered by the composer as a sticky option, and a
//! prefill must never become the user's next-chat default.

use mast_proto::{
    ExplicitChoice, FieldSource, HarnessId, LaunchRole, ReasoningLevel, ResolvedModelSetting,
    StandingRoleKind, WorkOutlineSnapshot, resolve,
};

use crate::manager_models::harness_of;

/// The picks a dialog was seeded with and the text that names their source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Prefill {
    pub(super) harness: Option<HarnessId>,
    pub(super) model: Option<String>,
    pub(super) reasoning: Option<ReasoningLevel>,
    /// "from project default", or one phrase per field when they differ.
    pub(super) label: String,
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

fn label_of(resolved: &ResolvedModelSetting) -> String {
    let model = resolved.model.value.as_ref().and_then(|_| source_phrase(&resolved.model.source));
    let effort = resolved.effort.value.as_ref().and_then(|_| source_phrase(&resolved.effort.source));
    let mut label = match (model, effort) {
        (None, None) => return "Built-in default".to_owned(),
        (Some(model), None) => format!("model from {model}"),
        (None, Some(effort)) => format!("effort from {effort}"),
        (Some(model), Some(effort)) if model == effort => format!("from {model}"),
        (Some(model), Some(effort)) => format!("model from {model} · effort from {effort}"),
    };
    if resolved.context_window.value.is_some() {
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
    Some(Prefill {
        harness,
        model: model.and_then(|model| model.model.clone()),
        reasoning,
        label: label_of(&resolved),
    })
}

impl Prefill {
    /// Whether the dialog's picks are still the seeded ones.
    pub(super) fn unchanged(&self, harness: Option<HarnessId>, model: Option<&str>, reasoning: Option<ReasoningLevel>) -> bool {
        self.harness.is_none_or(|seeded| harness == Some(seeded))
            && self.model.as_deref().is_none_or(|seeded| model == Some(seeded))
            && self.reasoning.is_none_or(|seeded| reasoning == Some(seeded))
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
    fn a_window_is_noted_but_never_seeded() {
        let snapshot = snapshot_with(RoleModelSetting {
            model: model("claude-sonnet-5-5"),
            context_window: FieldSetting::Value(200_000),
            ..Default::default()
        });
        let prefill = plan(&snapshot, LAUNCH, None).expect("seeded");
        assert!(prefill.label.ends_with("context window not prefilled (Codex only)"), "{}", prefill.label);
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
        assert!(prefill.unchanged(harness, model_id, Some(ReasoningLevel::High)));
        assert!(!prefill.unchanged(harness, model_id, Some(ReasoningLevel::Low)));
        assert!(!prefill.unchanged(harness, Some("claude-opus-5-5"), Some(ReasoningLevel::High)));
        assert!(!prefill.unchanged(Some(HarnessId::Codex), model_id, Some(ReasoningLevel::High)));
    }
}
