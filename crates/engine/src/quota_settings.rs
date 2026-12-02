//! Persisted quota cap settings: the cap mode plus the global soft, hard and
//! freeze caps, stored per profile in `quota-settings.json`.
//!
//! The file holds only what the user chooses. Poll intervals and the
//! reservation TTL stay with [`BrokerConfig`]. Nothing here runs a broker:
//! whoever builds one calls [`load`], applies the caps with
//! [`QuotaSettings::apply_to`] before `QuotaBroker::new`, and passes
//! [`QuotaSettings::policy`] to `QuotaBroker::dispatch`.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mast_proto::ProviderQuotaPolicy;
use serde::{Deserialize, Serialize};

use crate::quota_broker::{BrokerConfig, InvalidBrokerConfig, Provider, effective_cap};

const FILE_NAME: &str = "quota-settings.json";

/// Also the wire shape of `GetQuotaSettings` and `SetQuotaSettings`. Every
/// field is required, so a partial save can never silently reset the cap mode;
/// unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSettings {
    pub policy: ProviderQuotaPolicy,
    pub soft_cap: f32,
    pub hard_cap: f32,
    pub freeze_cap: f32,
    /// Per-provider hard caps, keyed by harness id (`claude-code`, `codex`,
    /// `antigravity`). A provider without an entry uses `hard_cap`. Each entry
    /// stays inside [`PROVIDER_HARD_CAP_RANGE`] and above the soft cap. Absent
    /// in older files, which load as an empty map.
    #[serde(default)]
    pub provider_hard_caps: BTreeMap<String, f32>,
    /// "Ignore quota limits" switches, one per scope. Absent in older files.
    #[serde(default)]
    pub overrides: Vec<QuotaOverride>,
}

/// What a quota override covers. A work item covers itself and its
/// descendants; a Space covers every chat in it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum OverrideScope {
    #[serde(rename_all = "camelCase")]
    Space { space_id: String },
    #[serde(rename_all = "camelCase")]
    WorkItem {
        space_id: String,
        work_item_id: String,
    },
}

/// One active "ignore quota limits" switch. With it on, the scope's chats
/// skip the soft, hard and freeze caps and in-flight reservations, and run
/// until the provider itself refuses. `until` is an optional expiry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaOverride {
    pub scope: OverrideScope,
    #[serde(default)]
    pub until: Option<chrono::DateTime<chrono::Utc>>,
}

impl QuotaOverride {
    pub fn is_active(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.until.is_none_or(|until| now < until)
    }
}

/// The range a per-provider hard cap may take (50%..=95%).
pub const PROVIDER_HARD_CAP_RANGE: std::ops::RangeInclusive<f32> = 0.50..=0.95;

impl Default for QuotaSettings {
    fn default() -> Self {
        let caps = BrokerConfig::default();
        Self {
            policy: ProviderQuotaPolicy::default(),
            soft_cap: caps.soft_cap,
            hard_cap: caps.hard_cap,
            freeze_cap: caps.freeze_cap,
            provider_hard_caps: BTreeMap::new(),
            overrides: Vec::new(),
        }
    }
}

impl QuotaSettings {
    /// Hard and freeze caps must each be above the soft cap.
    pub fn validate(&self) -> Result<(), InvalidBrokerConfig> {
        let mut config = BrokerConfig::default();
        self.apply_to(&mut config);
        config.validate()?;
        let mut seen = std::collections::BTreeSet::new();
        let bad_override = self.overrides.iter().any(|entry| {
            let named = match &entry.scope {
                OverrideScope::Space { space_id } => !space_id.is_empty(),
                OverrideScope::WorkItem {
                    space_id,
                    work_item_id,
                } => !space_id.is_empty() && !work_item_id.is_empty(),
            };
            !named || !seen.insert(entry.scope.clone())
        });
        if bad_override {
            return Err(InvalidBrokerConfig::Override);
        }
        for (provider, cap) in &self.provider_hard_caps {
            let fits = !provider.is_empty()
                && PROVIDER_HARD_CAP_RANGE.contains(cap)
                && self.soft_cap < *cap;
            if !fits {
                return Err(InvalidBrokerConfig::Caps {
                    soft_cap: self.soft_cap,
                    hard_cap: *cap,
                    freeze_cap: self.freeze_cap,
                });
            }
        }
        Ok(())
    }

    /// The active override covering a chat in `space_id` whose work item and
    /// ancestors are `work_items` (innermost first). The nearest work item wins
    /// over the Space. Expired entries never match.
    pub fn override_for(
        &self,
        space_id: &str,
        work_items: &[String],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Option<&QuotaOverride> {
        let active = |scope: &OverrideScope| {
            self.overrides
                .iter()
                .find(|entry| entry.is_active(now) && entry.scope == *scope)
        };
        work_items
            .iter()
            .find_map(|id| {
                active(&OverrideScope::WorkItem {
                    space_id: space_id.to_owned(),
                    work_item_id: id.clone(),
                })
            })
            .or_else(|| {
                active(&OverrideScope::Space {
                    space_id: space_id.to_owned(),
                })
            })
    }

    /// Whether any work-item override exists for `space_id`, so callers can
    /// skip reading the work outline when none does.
    pub fn has_work_item_override(&self, space_id: &str) -> bool {
        self.overrides.iter().any(|entry| {
            matches!(&entry.scope, OverrideScope::WorkItem { space_id: s, .. } if s == space_id)
        })
    }

    /// The hard cap a provider is held to: its own entry, else the global one.
    pub fn hard_cap_for(&self, provider: &str) -> f32 {
        self.provider_hard_caps
            .get(provider)
            .copied()
            .unwrap_or(self.hard_cap)
    }

    /// What admission and the usage bars apply in the saved mode.
    pub fn effective_cap_for(&self, provider: &str) -> f32 {
        effective_cap(self.policy, self.hard_cap_for(provider), self.freeze_cap)
    }

    /// Set the mode and caps on `config` without changing its poll settings.
    /// Entries for ids the broker does not dispatch to are ignored.
    pub fn apply_to(&self, config: &mut BrokerConfig) {
        config.policy = self.policy;
        config.soft_cap = self.soft_cap;
        config.hard_cap = self.hard_cap;
        config.freeze_cap = self.freeze_cap;
        config.provider_hard_caps = Provider::ALL
            .map(|provider| self.provider_hard_caps.get(provider.harness_id()).copied());
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error(transparent)]
    Invalid(#[from] InvalidBrokerConfig),
    #[error("could not save quota settings: {0}")]
    Io(#[from] io::Error),
}

fn path(store_root: &Path) -> PathBuf {
    store_root.join(FILE_NAME)
}

/// The saved settings, or the defaults when there is no file. A file that
/// cannot be read, parsed or validated also yields the defaults, with a
/// logged warning; it is left on disk until the next save.
pub fn load(store_root: &Path) -> QuotaSettings {
    let path = path(store_root);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), %error, "quota settings unreadable; using defaults");
            }
            return QuotaSettings::default();
        }
    };
    let parsed = serde_json::from_slice::<QuotaSettings>(&bytes)
        .map_err(|error| error.to_string())
        .and_then(|settings| match settings.validate() {
            Ok(()) => Ok(settings),
            Err(error) => Err(error.to_string()),
        });
    parsed.unwrap_or_else(|error| {
        tracing::warn!(path = %path.display(), %error, "quota settings invalid; using defaults");
        QuotaSettings::default()
    })
}

/// Validate, then replace the file atomically. Invalid caps write nothing.
pub fn save(store_root: &Path, settings: &QuotaSettings) -> Result<(), SaveError> {
    settings.validate()?;
    let now = chrono::Utc::now();
    let mut settings = settings.clone();
    settings.overrides.retain(|entry| entry.is_active(now));
    let json = serde_json::to_vec_pretty(&settings).map_err(io::Error::from)?;
    // A unique temp file per save, so concurrent saves cannot interleave.
    let mut file = tempfile::NamedTempFile::new_in(store_root)?;
    file.write_all(&json)?;
    file.as_file().sync_all()?;
    file.persist(path(store_root))
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom() -> QuotaSettings {
        QuotaSettings {
            policy: ProviderQuotaPolicy::PinnedFreeze,
            soft_cap: 0.60,
            hard_cap: 0.70,
            freeze_cap: 0.80,
            provider_hard_caps: BTreeMap::from([("codex".to_owned(), 0.75)]),
            overrides: Vec::new(),
        }
    }

    fn at(hour: u32) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Utc.with_ymd_and_hms(2030, 1, 1, hour, 0, 0).unwrap()
    }

    fn space(id: &str, until: Option<chrono::DateTime<chrono::Utc>>) -> QuotaOverride {
        QuotaOverride {
            scope: OverrideScope::Space { space_id: id.into() },
            until,
        }
    }

    fn item(space_id: &str, id: &str) -> QuotaOverride {
        QuotaOverride {
            scope: OverrideScope::WorkItem {
                space_id: space_id.into(),
                work_item_id: id.into(),
            },
            until: None,
        }
    }

    #[test]
    fn overrides_default_empty_and_round_trip_with_camel_case() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            r#"{"policy":"pinnedFreeze","softCap":0.6,"hardCap":0.7,"freezeCap":0.8}"#,
        )
        .unwrap();
        assert!(load(dir.path()).overrides.is_empty());
        let far = chrono::Utc::now() + chrono::Duration::days(2);
        let saved = QuotaSettings {
            overrides: vec![space("s1", Some(far)), item("s1", "w1")],
            ..custom()
        };
        save(dir.path(), &saved).unwrap();
        assert_eq!(load(dir.path()), saved);
        let value = serde_json::to_value(&saved).unwrap();
        assert_eq!(value["overrides"][0]["scope"]["kind"], "space");
        assert_eq!(value["overrides"][0]["scope"]["spaceId"], "s1");
        assert_eq!(value["overrides"][1]["scope"]["workItemId"], "w1");
        assert!(value["overrides"][1]["until"].is_null());
    }

    #[test]
    fn override_scopes_isolate_and_the_nearest_work_item_wins() {
        let settings = QuotaSettings {
            overrides: vec![item("s1", "project"), space("s2", None)],
            ..custom()
        };
        let chain = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        // A child of the overridden project is covered; a sibling project is not.
        assert!(settings.override_for("s1", &chain(&["child", "project"]), at(0)).is_some());
        assert!(settings.override_for("s1", &chain(&["child", "other"]), at(0)).is_none());
        assert!(settings.override_for("s1", &[], at(0)).is_none());
        // The same item id in another Space does not match.
        assert!(settings.override_for("s3", &chain(&["project"]), at(0)).is_none());
        // A Space override covers every chat in that Space only.
        assert!(settings.override_for("s2", &[], at(0)).is_some());
        assert!(settings.has_work_item_override("s1"));
        assert!(!settings.has_work_item_override("s2"));
    }

    #[test]
    fn expired_overrides_never_match_and_are_pruned_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let settings = QuotaSettings {
            overrides: vec![space("s1", Some(at(12)))],
            ..custom()
        };
        assert!(settings.override_for("s1", &[], at(11)).is_some());
        assert!(settings.override_for("s1", &[], at(12)).is_none(), "expiry instant is exclusive");
        assert!(settings.override_for("s1", &[], at(13)).is_none());
        // 2030 is still in the future, so it survives a save; a past one is dropped.
        save(dir.path(), &settings).unwrap();
        assert_eq!(load(dir.path()).overrides.len(), 1);
        let past = QuotaSettings {
            overrides: vec![space("s1", Some(at(0) - chrono::Duration::days(3650)))],
            ..custom()
        };
        save(dir.path(), &past).unwrap();
        assert!(load(dir.path()).overrides.is_empty());
    }

    #[test]
    fn invalid_overrides_are_rejected() {
        for overrides in [
            vec![space("", None)],
            vec![item("s1", "")],
            vec![space("s1", None), space("s1", None)],
        ] {
            let settings = QuotaSettings { overrides, ..custom() };
            assert!(matches!(settings.validate(), Err(InvalidBrokerConfig::Override)));
        }
    }

    #[test]
    fn defaults_follow_the_broker_when_there_is_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load(dir.path());
        let broker = BrokerConfig::default();
        assert_eq!(settings.policy, ProviderQuotaPolicy::BalancedFailover);
        assert_eq!(
            (settings.soft_cap, settings.hard_cap, settings.freeze_cap),
            (broker.soft_cap, broker.hard_cap, broker.freeze_cap)
        );
        assert!(!path(dir.path()).exists(), "loading writes nothing");
    }

    #[test]
    fn save_round_trips_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &custom()).unwrap();
        assert_eq!(load(dir.path()), custom());
        save(dir.path(), &QuotaSettings::default()).unwrap();
        assert_eq!(load(dir.path()), QuotaSettings::default());
        let files = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(files, 1, "no temp file is left behind");
    }

    #[test]
    fn file_and_wire_use_camel_case() {
        let value = serde_json::to_value(custom()).unwrap();
        assert_eq!(value["policy"], "pinnedFreeze");
        for key in ["softCap", "hardCap", "freezeCap"] {
            assert!(value[key].is_number(), "{key}");
        }
    }

    #[test]
    fn provider_hard_cap_boundaries_at_the_range_ends() {
        let with = |soft_cap: f32, cap: f32, freeze_cap: f32| QuotaSettings {
            soft_cap,
            hard_cap: 0.70,
            freeze_cap,
            provider_hard_caps: BTreeMap::from([("codex".to_owned(), cap)]),
            ..QuotaSettings::default()
        };
        // A saved provider cap can be higher than the pinned freeze setting.
        assert!(with(0.60, 0.95, 0.96).validate().is_ok());
        assert!(with(0.60, 0.95, 1.0).validate().is_ok());
        assert!(with(0.60, 0.95, 0.80).validate().is_ok());
        assert!(with(0.60, 0.951, 0.99).validate().is_err());
        // 0.50 saves only with a soft cap below it.
        assert!(with(0.49, 0.50, 0.80).validate().is_ok());
        assert!(with(0.50, 0.50, 0.80).validate().is_err());
        assert!(with(0.40, 0.499, 0.80).validate().is_err());
    }

    #[test]
    fn save_rejects_bad_caps_and_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &custom()).unwrap();
        for (soft_cap, hard_cap, freeze_cap) in [
            (0.0, 0.7, 0.8),
            (0.7, 0.7, 0.8),
            (0.6, 0.8, 0.6),
            (0.8, 0.7, 0.9),
            (0.6, 0.7, 1.01),
            (f32::NAN, 0.7, 0.8),
        ] {
            let bad = QuotaSettings {
                soft_cap,
                hard_cap,
                freeze_cap,
                ..custom()
            };
            assert!(matches!(save(dir.path(), &bad), Err(SaveError::Invalid(_))));
        }
        assert_eq!(load(dir.path()), custom());
    }

    #[test]
    fn corrupt_partial_or_invalid_files_load_as_defaults() {
        let dir = tempfile::tempdir().unwrap();
        for text in [
            "{not json",
            "",
            "[]",
            r#"{"policy":"pinnedFreeze"}"#,
            r#"{"policy":"somethingElse","softCap":0.6,"hardCap":0.7,"freezeCap":0.8}"#,
            r#"{"policy":"pinnedFreeze","softCap":0.9,"hardCap":0.7,"freezeCap":0.8}"#,
        ] {
            std::fs::write(path(dir.path()), text).unwrap();
            assert_eq!(load(dir.path()), QuotaSettings::default(), "{text}");
            assert_eq!(std::fs::read_to_string(path(dir.path())).unwrap(), text);
        }
        save(dir.path(), &custom()).unwrap();
        assert_eq!(load(dir.path()), custom(), "saving recovers");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            r#"{"policy":"pinnedFreeze","softCap":0.6,"hardCap":0.7,"freezeCap":0.8,"later":1}"#,
        )
        .unwrap();
        let expected = QuotaSettings {
            provider_hard_caps: BTreeMap::new(),
            ..custom()
        };
        assert_eq!(load(dir.path()), expected);
    }

    #[test]
    fn provider_hard_caps_default_empty_validate_and_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            path(dir.path()),
            r#"{"policy":"pinnedFreeze","softCap":0.6,"hardCap":0.7,"freezeCap":0.8}"#,
        )
        .unwrap();
        let old = load(dir.path());
        assert!(old.provider_hard_caps.is_empty());
        assert_eq!(old.hard_cap_for("codex"), 0.7);
        assert_eq!(custom().hard_cap_for("codex"), 0.75);
        assert_eq!(custom().hard_cap_for("claude-code"), 0.70);
        for bad in [0.49, 0.96, 0.60, f32::NAN] {
            let settings = QuotaSettings {
                provider_hard_caps: BTreeMap::from([("codex".to_owned(), bad)]),
                ..custom()
            };
            assert!(settings.validate().is_err(), "{bad}");
            assert!(matches!(
                save(dir.path(), &settings),
                Err(SaveError::Invalid(_))
            ));
        }
        let equal_to_freeze = QuotaSettings {
            provider_hard_caps: BTreeMap::from([("codex".to_owned(), custom().freeze_cap)]),
            ..custom()
        };
        save(dir.path(), &equal_to_freeze).unwrap();
        let reloaded = load(dir.path());
        assert_eq!(reloaded, equal_to_freeze);
        assert_eq!(reloaded.effective_cap_for("codex"), 0.80);
    }

    #[test]
    fn apply_to_sets_only_the_caps() {
        let mut config = BrokerConfig::default();
        custom().apply_to(&mut config);
        assert_eq!(config.hard_cap_for(Provider::Codex), 0.75);
        assert_eq!(config.hard_cap_for(Provider::ClaudeCode), 0.70);
        // Re-applying without an override clears the old one.
        let mut cleared = config;
        QuotaSettings::default().apply_to(&mut cleared);
        assert_eq!(cleared.provider_hard_caps, [None; 3]);
        assert_eq!(
            (config.soft_cap, config.hard_cap, config.freeze_cap),
            (0.60, 0.70, 0.80)
        );
        let defaults = BrokerConfig::default();
        assert_eq!(config.poll_interval, defaults.poll_interval);
        assert_eq!(config.agy_poll_interval, defaults.agy_poll_interval);
        assert_eq!(config.reservation_ttl, defaults.reservation_ttl);
        config.validate().unwrap();
    }
}
