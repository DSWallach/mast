//! Sticky composer defaults — the new-chat "remember my last picks" store
//! (zeron parity: localStorage `zeron.composer.defaults:v1`, defaults.ts).
//!
//! A small JSON file beside `ui-settings.json` (that file is the shell's and
//! is saved debounced from its own boot-time copy, so the composer keeps its
//! own file rather than racing it): last harness, last model per harness
//! (id + label, so the chip names the pick before the model list loads),
//! last reasoning level, and last model option picks per harness. Written
//! synchronously on every pick (picks are rare); corrupt or missing files fall
//! back to defaults.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use mast_proto::{HarnessId, ReasoningLevel};

const FILE_NAME: &str = "composer-defaults.json";

/// Model option picks: option id → choice id (the `ChatConfig` shape).
pub type ModelOptions = serde_json::Map<String, serde_json::Value>;

/// Remembered model per harness — id plus display label, mirroring zeron's
/// `modelByHarness` storing the full `Model` object "so the pill never flashes
/// a raw id or 'Default'".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RememberedModel {
    pub id: String,
    pub label: String,
}

/// One starred model in the picker (t3code client-settings `favorites`,
/// keyed `provider:model`) — harness + model id, insertion-ordered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteModel {
    pub harness: HarnessId,
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ComposerDefaults {
    /// Last harness picked on the new-chat canvas.
    pub harness: Option<HarnessId>,
    /// Last model picked, per harness (restored on harness switch).
    pub model_by_harness: HashMap<HarnessId, RememberedModel>,
    /// Last reasoning level picked (global, like zeron's `reasoning` key).
    pub reasoning: Option<ReasoningLevel>,
    /// Last non-default model option picks (option id → choice id), per
    /// harness and model id. Model-scoped because each pick was validated
    /// against that model's catalog row, so it stays safe to send before the
    /// catalog reloads (the Claude harness appends `[1m]` to any model id).
    pub model_options_by_model: HashMap<HarnessId, HashMap<String, ModelOptions>>,
    /// Every model label ever seen (id → label), fed from catalog loads.
    /// The chip's fallback while a harness's list is still loading — a
    /// session whose configured model differs from the remembered pick
    /// would otherwise flash the raw id on switch.
    pub model_labels: HashMap<String, String>,
    /// Last device picked for new sessions (the composer's device selector).
    pub device: Option<String>,
    /// Last project picked for new sessions; `None` + `no_project` = the
    /// remembered "Don't work in a project" state.
    pub project: Option<String>,
    /// Remembered "Don't work in a project" opt-out.
    pub no_project: bool,
    /// Starred models (the picker's favorites rail), in starring order.
    pub favorites: Vec<FavoriteModel>,
}

impl ComposerDefaults {
    /// Load from `{data_dir}/composer-defaults.json`; defaults on any failure.
    pub fn load(data_dir: &Path) -> Self {
        match std::fs::read_to_string(Self::path(data_dir)) {
            Ok(text) => match serde_json::from_str::<ComposerDefaults>(&text) {
                Ok(defaults) => defaults,
                Err(err) => {
                    tracing::warn!(error = %err, "composer-defaults corrupt; using defaults");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// Write atomically (temp file + rename) so a crash mid-write never corrupts.
    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = super::write_target(&Self::path(data_dir));
        // Each writer owns its temporary file; overlapping windows must not
        // truncate or rename one another's in-progress writes.
        let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        let json = mast_proto::stable_json::to_vec_pretty_sorted(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.write_all(&json)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            #[cfg(unix)]
            std::fs::File::open(path.parent().unwrap_or(data_dir))?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(FILE_NAME)
    }

    /// The remembered model for a harness, if any.
    pub fn model_for(&self, harness: HarnessId) -> Option<&RememberedModel> {
        self.model_by_harness.get(&harness)
    }

    /// Remember a pick (zeron `saveDefaults({ harness, modelByHarness })`).
    pub fn remember_model(&mut self, harness: HarnessId, id: String, label: String) {
        self.harness = Some(harness);
        self.model_by_harness
            .insert(harness, RememberedModel { id, label });
    }

    /// The remembered option picks for one model, if any.
    pub fn model_options_for(&self, harness: HarnessId, model: &str) -> Option<&ModelOptions> {
        self.model_options_by_model.get(&harness)?.get(model)
    }

    /// Mutable option picks for one model, created empty on first use.
    pub fn model_options_mut(&mut self, harness: HarnessId, model: &str) -> &mut ModelOptions {
        self.model_options_by_model
            .entry(harness)
            .or_default()
            .entry(model.to_string())
            .or_default()
    }

    /// The cached display label for a model id, if ever seen.
    pub fn label_for(&self, id: &str) -> Option<&str> {
        self.model_labels.get(id).map(String::as_str)
    }

    /// Whether a model is starred.
    pub fn is_favorite(&self, harness: HarnessId, model: &str) -> bool {
        self.favorites
            .iter()
            .any(|f| f.harness == harness && f.model == model)
    }

    /// Star/unstar a model; returns whether it is starred AFTER the toggle.
    pub fn toggle_favorite(&mut self, harness: HarnessId, model: &str) -> bool {
        if let Some(at) = self
            .favorites
            .iter()
            .position(|f| f.harness == harness && f.model == model)
        {
            self.favorites.remove(at);
            false
        } else {
            self.favorites.push(FavoriteModel {
                harness,
                model: model.to_string(),
            });
            true
        }
    }

    /// Merge a loaded catalog into the label cache. Returns whether anything
    /// changed (callers only save when it did).
    pub fn remember_labels<'a>(
        &mut self,
        models: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> bool {
        let mut changed = false;
        for (id, label) in models {
            if self.model_labels.get(id).map(String::as_str) != Some(label) {
                self.model_labels.insert(id.to_string(), label.to_string());
                changed = true;
            }
        }
        changed
    }
}

/// Which of a prefilled launcher's picks the user changed from what it was
/// seeded with. A pick that was never seeded counts as changed: the launcher's
/// value for it is the composer's own unless the user moved it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangedPicks {
    /// The harness or the model.
    pub agent: bool,
    pub effort: bool,
    /// The context window (and the model options kept with it).
    pub window: bool,
}

impl ComposerDefaults {
    /// These defaults with only what the user changed in a launcher taken from
    /// the launcher's `picks`: a still-seeded field keeps this value, so a
    /// seeded default never becomes the next chat's sticky pick and a pick the
    /// composer made meanwhile is not overwritten. `harness` is the harness the
    /// launcher's chat started on. Starred models and cached labels are the
    /// user's own edits and are taken whole.
    pub fn adopting(
        &self,
        picks: &ComposerDefaults,
        harness: Option<HarnessId>,
        changed: ChangedPicks,
    ) -> ComposerDefaults {
        let mut adopted = self.clone();
        if changed.agent
            && let Some(harness) = harness.or(picks.harness)
        {
            adopted.harness = Some(harness);
            if let Some(model) = picks.model_for(harness) {
                adopted.model_by_harness.insert(harness, model.clone());
            }
        }
        if changed.effort {
            adopted.reasoning = picks.reasoning;
        }
        if changed.window || changed.agent {
            adopted.model_options_by_model = picks.model_options_by_model.clone();
        }
        adopted.model_labels.extend(
            picks
                .model_labels
                .iter()
                .map(|(id, label)| (id.clone(), label.clone())),
        );
        adopted.favorites = picks.favorites.clone();
        adopted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composer_and_launcher() -> (ComposerDefaults, ComposerDefaults) {
        let mut composer = ComposerDefaults {
            reasoning: Some(ReasoningLevel::Medium),
            ..Default::default()
        };
        composer.remember_model(HarnessId::ClaudeCode, "opus".into(), "Opus".into());
        let launcher = composer.clone();
        // The composer moves on while the launcher is open.
        composer.remember_model(HarnessId::ClaudeCode, "fable".into(), "Fable".into());
        composer.reasoning = Some(ReasoningLevel::Low);
        (composer, launcher)
    }

    #[test]
    fn adopting_keeps_every_still_seeded_field_the_composers() {
        let (composer, launcher) = composer_and_launcher();
        let adopted = composer.adopting(&launcher, Some(HarnessId::ClaudeCode), ChangedPicks::default());
        assert_eq!(adopted.model_for(HarnessId::ClaudeCode).map(|m| &*m.id), Some("fable"));
        assert_eq!(adopted.reasoning, Some(ReasoningLevel::Low));
        assert_eq!(adopted.harness, composer.harness);
    }

    #[test]
    fn adopting_takes_only_the_fields_the_user_changed() {
        let (composer, mut launcher) = composer_and_launcher();
        launcher.reasoning = Some(ReasoningLevel::High);
        let adopted = composer.adopting(
            &launcher,
            Some(HarnessId::ClaudeCode),
            ChangedPicks { effort: true, ..Default::default() },
        );
        assert_eq!(adopted.reasoning, Some(ReasoningLevel::High), "the changed effort is taken");
        assert_eq!(
            adopted.model_for(HarnessId::ClaudeCode).map(|m| &*m.id),
            Some("fable"),
            "the model the user left alone keeps the composer's value"
        );

        launcher.remember_model(HarnessId::Codex, "gpt".into(), "GPT".into());
        let adopted = composer.adopting(
            &launcher,
            Some(HarnessId::Codex),
            ChangedPicks { agent: true, ..Default::default() },
        );
        assert_eq!(adopted.harness, Some(HarnessId::Codex));
        assert_eq!(adopted.model_for(HarnessId::Codex).map(|m| &*m.id), Some("gpt"));
        assert_eq!(adopted.model_for(HarnessId::ClaudeCode).map(|m| &*m.id), Some("fable"));
        assert_eq!(adopted.reasoning, Some(ReasoningLevel::Low), "the effort the user left alone keeps the composer's value");
    }

    #[test]
    fn a_changed_window_takes_the_launchers_model_options() {
        let (composer, mut launcher) = composer_and_launcher();
        launcher
            .model_options_mut(HarnessId::Codex, "gpt")
            .insert("contextWindow".into(), "500000".into());
        let kept = composer.adopting(&launcher, None, ChangedPicks::default());
        assert!(kept.model_options_for(HarnessId::Codex, "gpt").is_none());
        let taken = composer.adopting(&launcher, None, ChangedPicks { window: true, ..Default::default() });
        assert!(taken.model_options_for(HarnessId::Codex, "gpt").is_some());
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = ComposerDefaults {
            harness: Some(HarnessId::ClaudeCode),
            reasoning: Some(ReasoningLevel::XHigh),
            ..Default::default()
        };
        defaults.remember_model(
            HarnessId::ClaudeCode,
            "claude-fable-5".into(),
            "Fable 5".into(),
        );
        defaults.remember_model(HarnessId::Codex, "gpt-5.2-codex".into(), "GPT-5.2".into());
        defaults
            .model_options_mut(HarnessId::ClaudeCode, "claude-fable-5")
            .insert("contextWindow".into(), "1m".into());
        defaults.save(dir.path()).unwrap();
        let loaded = ComposerDefaults::load(dir.path());
        assert_eq!(loaded, defaults);
        assert_eq!(
            loaded.model_for(HarnessId::ClaudeCode).map(|m| &*m.label),
            Some("Fable 5")
        );
    }

    #[test]
    fn resave_is_byte_identical_and_one_change_is_a_one_line_diff() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = ComposerDefaults::default();
        for (n, id) in ["m3", "m1", "m4", "m2", "m5", "m0"].into_iter().enumerate() {
            defaults
                .model_labels
                .insert(id.into(), format!("Label {n}"));
        }
        defaults.remember_model(HarnessId::Codex, "gpt".into(), "GPT".into());
        defaults.remember_model(HarnessId::ClaudeCode, "fable".into(), "Fable".into());
        defaults.save(dir.path()).unwrap();
        let path = ComposerDefaults::path(dir.path());
        let first = std::fs::read(&path).unwrap();

        for _ in 0..5 {
            ComposerDefaults::load(dir.path()).save(dir.path()).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), first);
        }

        let mut changed = ComposerDefaults::load(dir.path());
        changed.model_labels.insert("m3".into(), "Renamed".into());
        changed.save(dir.path()).unwrap();
        let after = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        let before = String::from_utf8(first).unwrap();
        let differing = before
            .lines()
            .zip(after.lines())
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(before.lines().count(), after.lines().count());
        assert_eq!(differing, 1);
    }

    #[test]
    fn files_in_any_key_order_still_load() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            ComposerDefaults::path(dir.path()),
            r#"{"modelLabels":{"z":"Z","a":"A"},"harness":"codex"}"#,
        )
        .unwrap();
        let loaded = ComposerDefaults::load(dir.path());
        assert_eq!(loaded.model_labels.get("a").map(String::as_str), Some("A"));
        assert_eq!(loaded.harness, Some(HarnessId::Codex));
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = tempfile::tempdir().unwrap();
        let target = dotfiles.path().join("composer-defaults.json");
        std::fs::write(&target, "{}").unwrap();
        let link = ComposerDefaults::path(dir.path());
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let defaults = ComposerDefaults {
            harness: Some(HarnessId::Codex),
            ..Default::default()
        };
        defaults.save(dir.path()).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(ComposerDefaults::load(dotfiles.path()), defaults);
    }

    #[test]
    fn missing_and_corrupt_files_yield_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            ComposerDefaults::load(dir.path()),
            ComposerDefaults::default()
        );
        std::fs::write(ComposerDefaults::path(dir.path()), "{nope").unwrap();
        assert_eq!(
            ComposerDefaults::load(dir.path()),
            ComposerDefaults::default()
        );
    }

    #[test]
    fn concurrent_projectless_saves_leave_a_complete_preference() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = dir.path();
                scope.spawn(move || {
                    let defaults = ComposerDefaults {
                        device: Some(format!("device-{i}")),
                        no_project: true,
                        ..Default::default()
                    };
                    for _ in 0..10 {
                        defaults.save(path).unwrap();
                        let saved = ComposerDefaults::load(path);
                        assert!(saved.no_project);
                        assert!(saved.project.is_none());
                        assert!(saved.device.is_some());
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn favorites_toggle_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = ComposerDefaults::default();
        assert!(defaults.toggle_favorite(HarnessId::ClaudeCode, "claude-opus-5"));
        assert!(defaults.toggle_favorite(HarnessId::Codex, "gpt-5.2-codex"));
        assert!(defaults.is_favorite(HarnessId::ClaudeCode, "claude-opus-5"));
        // Same id under a different harness is a distinct star.
        assert!(!defaults.is_favorite(HarnessId::Codex, "claude-opus-5"));
        defaults.save(dir.path()).unwrap();
        assert_eq!(ComposerDefaults::load(dir.path()), defaults);
        // Untoggle removes, preserving the other's order.
        assert!(!defaults.toggle_favorite(HarnessId::ClaudeCode, "claude-opus-5"));
        assert!(!defaults.is_favorite(HarnessId::ClaudeCode, "claude-opus-5"));
        assert!(defaults.is_favorite(HarnessId::Codex, "gpt-5.2-codex"));
    }

    #[test]
    fn remember_model_updates_harness_and_row() {
        let mut defaults = ComposerDefaults::default();
        defaults.remember_model(HarnessId::Codex, "m1".into(), "One".into());
        defaults.remember_model(HarnessId::Codex, "m2".into(), "Two".into());
        assert_eq!(defaults.harness, Some(HarnessId::Codex));
        assert_eq!(
            defaults.model_for(HarnessId::Codex).map(|m| &*m.id),
            Some("m2")
        );
        assert!(defaults.model_for(HarnessId::ClaudeCode).is_none());
    }
}
