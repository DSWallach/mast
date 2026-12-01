//! Per-role model defaults: the model, reasoning effort and context window a
//! launch starts with, set at the Space, on a project, or on any item (an item
//! override applies to its descendants too). Each field resolves on its own,
//! through the nearest level that sets it, so one pure function serves the UI
//! and every launch path.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::work_outline::WorkOutlineSnapshot;
use crate::{ReasoningLevel, StandingRoleKind, StandingRoleModel};

/// The role a launched chat plays. Snake case on the wire, shared with the
/// model statistics ledger. A role this build does not know reads as
/// [`LaunchRole::Unknown`], so a newer peer's value never fails a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchRole {
    Worker,
    Reviewer,
    /// Build/test runs and spec checks.
    Verifier,
    Lead,
    Manager,
    Coordinator,
    /// The Space root's assistant only.
    Assistant,
    #[serde(other)]
    Unknown,
}

impl LaunchRole {
    /// Every role a default can be set for.
    pub const ALL: [LaunchRole; 7] = [
        Self::Worker,
        Self::Reviewer,
        Self::Verifier,
        Self::Lead,
        Self::Manager,
        Self::Coordinator,
        Self::Assistant,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
            Self::Verifier => "verifier",
            Self::Lead => "lead",
            Self::Manager => "manager",
            Self::Coordinator => "coordinator",
            Self::Assistant => "assistant",
            Self::Unknown => "unknown",
        }
    }

    /// The role a standing role's launch plays.
    pub fn of_standing_role(kind: StandingRoleKind) -> Self {
        match kind {
            StandingRoleKind::Manager => Self::Manager,
            StandingRoleKind::Lead => Self::Lead,
            StandingRoleKind::Assistant => Self::Assistant,
        }
    }
}

/// One field of a role's default. Absent on the wire means `Inherit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum FieldSetting<T> {
    /// Take the next level up.
    #[default]
    Inherit,
    /// Let the router choose (read-only until the router lands).
    Auto,
    Value(T),
}

impl<T> FieldSetting<T> {
    pub fn is_inherit(&self) -> bool {
        matches!(self, Self::Inherit)
    }
}

/// A role's model, effort and context window at one level, plus the
/// fingerprint of the suggestion the user dismissed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleModelSetting {
    #[serde(default, skip_serializing_if = "FieldSetting::is_inherit")]
    pub model: FieldSetting<StandingRoleModel>,
    #[serde(default, skip_serializing_if = "FieldSetting::is_inherit")]
    pub effort: FieldSetting<ReasoningLevel>,
    #[serde(default, skip_serializing_if = "FieldSetting::is_inherit")]
    pub context_window: FieldSetting<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed: Option<String>,
}

impl RoleModelSetting {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The settings of every role at one level, keyed by the role's wire name so
/// a role a newer peer wrote survives a round trip through this build.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoleModelDefaults(pub BTreeMap<String, RoleModelSetting>);

impl RoleModelDefaults {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, role: LaunchRole) -> Option<&RoleModelSetting> {
        self.0.get(role.as_str())
    }

    /// Set `role`'s setting; an empty setting removes the entry.
    pub fn set(&mut self, role: LaunchRole, setting: RoleModelSetting) {
        if setting.is_empty() {
            self.0.remove(role.as_str());
        } else {
            self.0.insert(role.as_str().to_owned(), setting);
        }
    }
}

/// Where a resolved field came from, nearest first in the order of
/// [`resolve`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FieldSource {
    ExperimentPin,
    Explicit,
    Item { id: String },
    Project { id: String },
    Space,
    Auto,
    BuiltIn,
}

/// One resolved field. `value` is `None` for `Auto` and the built-in default,
/// where the launch path chooses (the built-in depends on the harness).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedField<T> {
    pub value: Option<T>,
    pub source: FieldSource,
}

/// The model, effort and window a launch resolves to, each with its source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedModelSetting {
    pub model: ResolvedField<StandingRoleModel>,
    pub effort: ResolvedField<ReasoningLevel>,
    pub context_window: ResolvedField<u64>,
    /// An experiment pins the model and the launch named another one. The
    /// launch refuses rather than run it.
    pub explicit_model_refused: bool,
}

/// What the launch itself names, and the experiment pin that outranks it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExplicitChoice {
    pub model: Option<StandingRoleModel>,
    pub effort: Option<ReasoningLevel>,
    pub context_window: Option<u64>,
    pub experiment_pin: Option<StandingRoleModel>,
}

/// One level of the hierarchy: its source and the role's setting there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLayer {
    pub source: FieldSource,
    pub setting: RoleModelSetting,
}

/// Whether `role` launches with the built-in context window when no level
/// sets one: the roles that took the Worker's 200K before (a Reviewer and a
/// Coordinator through the Worker fallback, now their own built-in).
fn has_builtin_window(role: LaunchRole) -> bool {
    matches!(role, LaunchRole::Worker | LaunchRole::Reviewer | LaunchRole::Coordinator)
}

/// The layers of `role` for `item_id`, nearest first: the item and each
/// ancestor (a project counts as the project default), the Space, then the
/// built-in. The role's own `role_model_defaults` entry is the only stored
/// source at every level.
pub fn layers_for(snapshot: &WorkOutlineSnapshot, item_id: &str, role: LaunchRole) -> Vec<ModelLayer> {
    let mut layers = Vec::new();
    let mut next = Some(item_id.to_owned());
    // The tree is repaired, but a depth bound keeps a bad snapshot from looping.
    for _ in 0..256 {
        let Some(id) = next.take() else { break };
        let Some(item) = snapshot.item(&id) else { break };
        let setting = item.model_defaults.get(role).cloned().unwrap_or_default();
        let source = if item.is_project {
            FieldSource::Project { id: item.id.clone() }
        } else {
            FieldSource::Item { id: item.id.clone() }
        };
        layers.push(ModelLayer { source, setting });
        next = item.parent_work_item_id.clone();
    }
    layers.push(ModelLayer {
        source: FieldSource::Space,
        setting: snapshot.space_settings.role_model_defaults.get(role).cloned().unwrap_or_default(),
    });
    if has_builtin_window(role) {
        layers.push(ModelLayer {
            source: FieldSource::BuiltIn,
            setting: RoleModelSetting {
                context_window: FieldSetting::Value(crate::work_outline::DEFAULT_WORKER_CONTEXT_WINDOW),
                ..Default::default()
            },
        });
    }
    layers
}

fn pick<T: Clone>(
    explicit: Option<T>,
    layers: &[ModelLayer],
    field: impl Fn(&RoleModelSetting) -> &FieldSetting<T>,
) -> ResolvedField<T> {
    if let Some(value) = explicit {
        return ResolvedField { value: Some(value), source: FieldSource::Explicit };
    }
    for layer in layers {
        match field(&layer.setting) {
            FieldSetting::Inherit => {}
            FieldSetting::Auto => return ResolvedField { value: None, source: FieldSource::Auto },
            FieldSetting::Value(value) => {
                return ResolvedField { value: Some(value.clone()), source: layer.source.clone() };
            }
        }
    }
    ResolvedField { value: None, source: FieldSource::BuiltIn }
}

/// Resolve from already-built layers. The order is: experiment pin, explicit
/// launch choice, nearest item override, project default, Space default,
/// `Auto`, built-in. Each field takes its own path.
pub fn resolve_layers(layers: &[ModelLayer], explicit: &ExplicitChoice) -> ResolvedModelSetting {
    let explicit_model_refused = explicit
        .experiment_pin
        .as_ref()
        .is_some_and(|pin| explicit.model.as_ref().is_some_and(|model| model != pin));
    let model = match &explicit.experiment_pin {
        Some(pin) => ResolvedField { value: Some(pin.clone()), source: FieldSource::ExperimentPin },
        None => pick(explicit.model.clone(), layers, |s| &s.model),
    };
    ResolvedModelSetting {
        model,
        effort: pick(explicit.effort, layers, |s| &s.effort),
        context_window: pick(explicit.context_window, layers, |s| &s.context_window),
        explicit_model_refused,
    }
}

/// What `role` at `item_id` launches with, each field with its source.
pub fn resolve(
    snapshot: &WorkOutlineSnapshot,
    item_id: &str,
    role: LaunchRole,
    explicit: &ExplicitChoice,
) -> ResolvedModelSetting {
    resolve_layers(&layers_for(snapshot, item_id, role), explicit)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn model(name: &str) -> StandingRoleModel {
        StandingRoleModel { harness: "claude-code".into(), model: Some(name.into()) }
    }

    fn layer(source: FieldSource, setting: RoleModelSetting) -> ModelLayer {
        ModelLayer { source, setting }
    }

    fn model_only(name: &str) -> RoleModelSetting {
        RoleModelSetting { model: FieldSetting::Value(model(name)), ..Default::default() }
    }

    #[test]
    fn a_launch_role_is_snake_case_and_an_unknown_one_reads_as_unknown() {
        for role in LaunchRole::ALL {
            assert_eq!(serde_json::to_value(role).unwrap(), json!(role.as_str()));
            assert_eq!(serde_json::from_value::<LaunchRole>(json!(role.as_str())).unwrap(), role);
        }
        assert_eq!(serde_json::from_value::<LaunchRole>(json!("build_runner")).unwrap(), LaunchRole::Unknown);
    }

    #[test]
    fn an_inherited_field_is_absent_on_the_wire_and_the_setting_round_trips() {
        let empty = RoleModelSetting::default();
        assert_eq!(serde_json::to_value(&empty).unwrap(), json!({}));
        assert_eq!(serde_json::from_value::<RoleModelSetting>(json!({})).unwrap(), empty);
        let setting = RoleModelSetting {
            model: FieldSetting::Auto,
            effort: FieldSetting::Value(ReasoningLevel::High),
            context_window: FieldSetting::Value(200_000),
            dismissed: Some("fp".into()),
        };
        let wire = serde_json::to_value(&setting).unwrap();
        assert_eq!(wire["model"], json!("auto"));
        assert_eq!(wire["effort"], json!({ "value": "high" }));
        assert_eq!(serde_json::from_value::<RoleModelSetting>(wire).unwrap(), setting);
    }

    #[test]
    fn role_defaults_keep_a_role_this_build_does_not_know_and_drop_an_emptied_one() {
        let wire = json!({ "worker": { "effort": { "value": "low" } }, "chef": { "model": "auto" } });
        let mut defaults: RoleModelDefaults = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&defaults).unwrap(), wire, "an unknown role is preserved");
        defaults.set(LaunchRole::Worker, RoleModelSetting::default());
        assert!(defaults.get(LaunchRole::Worker).is_none());
        assert_eq!(serde_json::to_value(&defaults).unwrap(), json!({ "chef": { "model": "auto" } }));
    }

    fn all_levels() -> Vec<ModelLayer> {
        vec![
            layer(FieldSource::Item { id: "leaf".into() }, RoleModelSetting::default()),
            layer(FieldSource::Item { id: "mid".into() }, model_only("item-model")),
            layer(FieldSource::Project { id: "proj".into() }, RoleModelSetting {
                model: FieldSetting::Value(model("project-model")),
                effort: FieldSetting::Value(ReasoningLevel::Low),
                ..Default::default()
            }),
            layer(FieldSource::Space, RoleModelSetting {
                model: FieldSetting::Value(model("space-model")),
                effort: FieldSetting::Value(ReasoningLevel::Max),
                context_window: FieldSetting::Value(128_000),
                dismissed: None,
            }),
        ]
    }

    #[test]
    fn each_field_resolves_on_its_own_through_the_nearest_level() {
        let resolved = resolve_layers(&all_levels(), &ExplicitChoice::default());
        assert_eq!(resolved.model.value, Some(model("item-model")));
        assert_eq!(resolved.model.source, FieldSource::Item { id: "mid".into() }, "the nearer item shadows the project");
        assert_eq!(resolved.effort.value, Some(ReasoningLevel::Low));
        assert_eq!(resolved.effort.source, FieldSource::Project { id: "proj".into() });
        assert_eq!(resolved.context_window.value, Some(128_000));
        assert_eq!(resolved.context_window.source, FieldSource::Space);
    }

    #[test]
    fn an_explicit_choice_beats_every_level_per_field_and_an_experiment_pin_beats_it() {
        let explicit = ExplicitChoice { effort: Some(ReasoningLevel::Ultra), ..Default::default() };
        let resolved = resolve_layers(&all_levels(), &explicit);
        assert_eq!(resolved.effort, ResolvedField { value: Some(ReasoningLevel::Ultra), source: FieldSource::Explicit });
        assert_eq!(resolved.model.source, FieldSource::Item { id: "mid".into() }, "the other fields are unaffected");
        assert!(!resolved.explicit_model_refused);

        let pinned = ExplicitChoice {
            model: Some(model("other")),
            experiment_pin: Some(model("pinned")),
            ..Default::default()
        };
        let resolved = resolve_layers(&all_levels(), &pinned);
        assert_eq!(resolved.model, ResolvedField { value: Some(model("pinned")), source: FieldSource::ExperimentPin });
        assert!(resolved.explicit_model_refused, "the pin refuses another explicit model");
        let same = ExplicitChoice { model: Some(model("pinned")), experiment_pin: Some(model("pinned")), ..Default::default() };
        assert!(!resolve_layers(&all_levels(), &same).explicit_model_refused);
    }

    #[test]
    fn auto_stops_the_search_and_nothing_set_is_the_built_in() {
        let layers = vec![
            layer(FieldSource::Item { id: "i".into() }, RoleModelSetting { model: FieldSetting::Auto, ..Default::default() }),
            layer(FieldSource::Space, model_only("space-model")),
        ];
        let resolved = resolve_layers(&layers, &ExplicitChoice::default());
        assert_eq!(resolved.model, ResolvedField { value: None, source: FieldSource::Auto });
        assert_eq!(resolved.effort, ResolvedField { value: None, source: FieldSource::BuiltIn });
        let none = resolve_layers(&[layer(FieldSource::Space, RoleModelSetting::default())], &ExplicitChoice::default());
        assert_eq!(none.model.source, FieldSource::BuiltIn);
        assert_eq!(none.context_window.source, FieldSource::BuiltIn);
    }

    #[test]
    fn the_built_in_window_is_200k_for_worker_reviewer_and_coordinator_and_never_comes_from_worker() {
        let snapshot = WorkOutlineSnapshot::unavailable("s", true, 1);
        for role in [LaunchRole::Worker, LaunchRole::Reviewer, LaunchRole::Coordinator] {
            let resolved = resolve(&snapshot, "none", role, &ExplicitChoice::default());
            assert_eq!(
                resolved.context_window,
                ResolvedField { value: Some(crate::work_outline::DEFAULT_WORKER_CONTEXT_WINDOW), source: FieldSource::BuiltIn },
                "{role:?}"
            );
        }
        let manager = resolve(&snapshot, "none", LaunchRole::Manager, &ExplicitChoice::default());
        assert_eq!(manager.context_window, ResolvedField { value: None, source: FieldSource::BuiltIn });

        // A Worker default at the Space does not reach the Reviewer or the Coordinator.
        let mut snapshot = snapshot;
        snapshot.space_settings.role_model_defaults.set(LaunchRole::Worker, RoleModelSetting {
            model: FieldSetting::Value(model("worker-model")),
            context_window: FieldSetting::Value(128_000),
            ..Default::default()
        });
        let worker = resolve(&snapshot, "none", LaunchRole::Worker, &ExplicitChoice::default());
        assert_eq!(worker.context_window, ResolvedField { value: Some(128_000), source: FieldSource::Space });
        for role in [LaunchRole::Reviewer, LaunchRole::Coordinator] {
            let resolved = resolve(&snapshot, "none", role, &ExplicitChoice::default());
            assert_eq!(resolved.model, ResolvedField { value: None, source: FieldSource::BuiltIn }, "{role:?}");
            assert_eq!(resolved.context_window.source, FieldSource::BuiltIn, "{role:?}");
        }
    }
}
