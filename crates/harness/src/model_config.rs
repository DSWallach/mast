//! Runtime model catalog file (`models.json` in the engine data directory).
//!
//! The file adds or overrides model rows for any harness without a rebuild.
//! Per model id and harness the precedence is file, then built-in, then live
//! discovery, merged field by field: a field the file omits keeps the value
//! the lower layers produced. The file cannot remove a model. It never holds
//! credentials; unknown fields make the whole file invalid.
//!
//! Every read compares the file's bytes with the last ones seen, so a valid
//! edit applies to the next catalog read or launch without a restart. An
//! invalid file keeps the last valid configuration (built-ins when none was
//! ever valid) and records which entries are invalid.
use mast_proto::{HarnessId, Model, ModelOption, ReasoningLevel};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

pub const FORMAT: &str = "mast.models/v1";
pub const FILE_NAME: &str = "models.json";
pub const STATUS_FILE_NAME: &str = "models.status.json";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelCapabilities {
    /// The CLI accepts `--effort xhigh` natively; otherwise it clamps to `max`.
    #[serde(default)]
    pub xhigh_native: Option<bool>,
    /// A long context window is selected with the `[1m]` model id suffix.
    #[serde(default)]
    pub context_window_suffix: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub reasoning_levels: Option<Vec<ReasoningLevel>>,
    #[serde(default)]
    pub options: Option<Vec<ModelOption>>,
    #[serde(default)]
    pub capabilities: Option<ModelCapabilities>,
}

impl ModelEntry {
    fn merge_into(&self, model: &mut Model) {
        if let Some(label) = &self.label {
            model.label = label.clone();
        }
        if let Some(description) = &self.description {
            model.description = Some(description.clone());
        }
        if let Some(levels) = &self.reasoning_levels {
            model.reasoning_levels = levels.clone();
        }
        if let Some(options) = &self.options {
            model.options = options.clone();
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct HarnessSection {
    default_model: Option<String>,
    models: Vec<ModelEntry>,
}

/// One validated config file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedConfig {
    harnesses: HashMap<HarnessId, HarnessSection>,
}

impl ResolvedConfig {
    /// Layer the file's entries over `models` (built-in plus discovered rows).
    pub fn apply(&self, harness: HarnessId, mut models: Vec<Model>) -> Vec<Model> {
        let Some(section) = self.harnesses.get(&harness) else {
            return models;
        };
        for entry in &section.models {
            if let Some(model) = models.iter_mut().find(|m| m.id == entry.id) {
                entry.merge_into(model);
            } else {
                let mut model = Model {
                    id: entry.id.clone(),
                    label: entry.id.clone(),
                    description: None,
                    reasoning_levels: vec![],
                    options: vec![],
                };
                entry.merge_into(&mut model);
                models.push(model);
            }
        }
        models
    }

    pub fn default_model(&self, harness: HarnessId) -> Option<&str> {
        self.harnesses
            .get(&harness)
            .and_then(|section| section.default_model.as_deref())
    }

    /// The file's capability flags for `model`, ignoring a `[1m]` suffix.
    pub fn capabilities(&self, harness: HarnessId, model: &str) -> Option<&ModelCapabilities> {
        let id = model.strip_suffix("[1m]").unwrap_or(model);
        self.harnesses
            .get(&harness)?
            .models
            .iter()
            .find(|entry| entry.id == id)?
            .capabilities
            .as_ref()
    }
}

fn parse_entry(value: &Value) -> Result<ModelEntry, String> {
    let mut entry: ModelEntry = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    entry.id = entry.id.trim().to_owned();
    if entry.id.is_empty() {
        return Err("id: must not be empty".into());
    }
    if entry.label.as_deref().is_some_and(|l| l.trim().is_empty()) {
        return Err("label: must not be empty".into());
    }
    if let Some(options) = &entry.options {
        for (i, option) in options.iter().enumerate() {
            if option.choices.is_empty() {
                return Err(format!("options[{i}].choices: must not be empty"));
            }
            if !option.choices.iter().any(|c| c.id == option.default_choice) {
                return Err(format!(
                    "options[{i}].defaultChoice: {:?} is not one of the choices",
                    option.default_choice
                ));
            }
            if options[..i].iter().any(|o| o.id == option.id) {
                return Err(format!("options[{i}].id: duplicate option {:?}", option.id));
            }
        }
    }
    Ok(entry)
}

/// Parse and validate a whole file. Every invalid entry is reported with its
/// path; any error rejects the file.
pub fn parse(bytes: &[u8]) -> Result<ResolvedConfig, Vec<String>> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| vec![format!("not valid JSON: {e}")])?;
    let Some(root) = value.as_object() else {
        return Err(vec!["top level must be an object".into()]);
    };
    let mut errors = Vec::new();
    match root.get("format").and_then(Value::as_str) {
        Some(FORMAT) => {}
        Some(other) => errors.push(format!("format: unsupported {other:?}, expected {FORMAT:?}")),
        None => errors.push(format!("format: missing, expected {FORMAT:?}")),
    }
    for key in root.keys() {
        if key != "format" && key != "harnesses" {
            errors.push(format!("{key}: unknown field"));
        }
    }
    let mut config = ResolvedConfig::default();
    match root.get("harnesses") {
        None => {}
        Some(Value::Object(harnesses)) => {
            for (name, section) in harnesses {
                let path = format!("harnesses.{name}");
                let Ok(id) = serde_json::from_value::<HarnessId>(Value::String(name.clone()))
                else {
                    errors.push(format!("{path}: unknown harness"));
                    continue;
                };
                let Some(section) = section.as_object() else {
                    errors.push(format!("{path}: must be an object"));
                    continue;
                };
                let mut parsed = HarnessSection::default();
                for (key, value) in section {
                    match key.as_str() {
                        "defaultModel" => match value.as_str().map(str::trim) {
                            Some(model) if !model.is_empty() => {
                                parsed.default_model = Some(model.to_owned());
                            }
                            _ => errors.push(format!(
                                "{path}.defaultModel: must be a non-empty string"
                            )),
                        },
                        "models" => {
                            let Some(entries) = value.as_array() else {
                                errors.push(format!("{path}.models: must be an array"));
                                continue;
                            };
                            for (i, entry) in entries.iter().enumerate() {
                                let name = entry
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(|id| format!(" ({id})"))
                                    .unwrap_or_default();
                                match parse_entry(entry) {
                                    Ok(entry) => {
                                        if parsed.models.iter().any(|m| m.id == entry.id) {
                                            errors.push(format!(
                                                "{path}.models[{i}]{name}: duplicate model id"
                                            ));
                                        } else {
                                            parsed.models.push(entry);
                                        }
                                    }
                                    Err(message) => {
                                        errors.push(format!("{path}.models[{i}]{name}: {message}"));
                                    }
                                }
                            }
                        }
                        other => errors.push(format!("{path}.{other}: unknown field")),
                    }
                }
                config.harnesses.insert(id, parsed);
            }
        }
        Some(_) => errors.push("harnesses: must be an object".into()),
    }
    if errors.is_empty() { Ok(config) } else { Err(errors) }
}

/// What a catalog read or launch sees right now.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub config: Arc<ResolvedConfig>,
    /// Why the file on disk was rejected; empty when it is valid or absent.
    pub errors: Vec<String>,
}

#[derive(Default)]
struct State {
    seen: bool,
    bytes: Option<Vec<u8>>,
    snapshot: Snapshot,
}

pub struct ModelConfig {
    path: PathBuf,
    state: Mutex<State>,
}

impl ModelConfig {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(State::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-read the file when its bytes changed and return the config in force.
    ///
    /// The file is read before the lock is taken, so the lock never covers
    /// disk IO; async callers still run this on a blocking thread.
    pub fn current(&self) -> Snapshot {
        let read = match std::fs::read(&self.path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", self.path.display())),
        };
        let (snapshot, changed, present) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match read {
                Err(message) => {
                    // The next successful read must be parsed even when its
                    // bytes match the last good ones, or this error would stick.
                    state.seen = false;
                    let changed = state.snapshot.errors != [message.clone()];
                    if changed {
                        tracing::warn!(%message, "Model config unreadable; keeping the previous catalog");
                        state.snapshot.errors = vec![message];
                    }
                    (state.snapshot.clone(), changed, true)
                }
                Ok(read) => {
                    if state.seen && state.bytes == read {
                        return state.snapshot.clone();
                    }
                    state.seen = true;
                    state.bytes = read.clone();
                    let present = read.is_some();
                    match read {
                        None => state.snapshot = Snapshot::default(),
                        Some(bytes) => match parse(&bytes) {
                            Ok(config) => {
                                state.snapshot = Snapshot {
                                    config: Arc::new(config),
                                    errors: vec![],
                                };
                            }
                            Err(errors) => {
                                tracing::warn!(
                                    path = %self.path.display(),
                                    errors = %errors.join("; "),
                                    "Model config invalid; keeping the previous catalog"
                                );
                                state.snapshot.errors = errors;
                            }
                        },
                    }
                    (state.snapshot.clone(), true, present)
                }
            }
        };
        if changed {
            self.write_status(&snapshot, present);
        }
        snapshot
    }

    /// A small file beside the config so an invalid entry is visible without
    /// reading logs. Removed once the config file itself is gone.
    fn write_status(&self, snapshot: &Snapshot, present: bool) {
        let path = self.path.with_file_name(STATUS_FILE_NAME);
        let result = if present {
            let body = serde_json::json!({
                "valid": snapshot.errors.is_empty(),
                "errors": snapshot.errors,
            });
            serde_json::to_vec_pretty(&body)
                .map_err(std::io::Error::from)
                .and_then(|bytes| std::fs::write(&path, bytes))
        } else {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        };
        if let Err(error) = result {
            tracing::debug!(%error, "Could not update the model config status file");
        }
    }
}

static ACTIVE: RwLock<Option<Arc<ModelConfig>>> = RwLock::new(None);
static BY_DIR: Mutex<Option<HashMap<PathBuf, Arc<ModelConfig>>>> = Mutex::new(None);

/// The config for one engine data directory (`<dir>/models.json`). Every
/// caller with the same directory shares one instance, so engines sharing a
/// process (tests) never see each other's files.
pub fn for_dir(dir: &Path) -> Arc<ModelConfig> {
    BY_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_or_insert_with(HashMap::new)
        .entry(dir.to_owned())
        .or_insert_with(|| Arc::new(ModelConfig::new(dir.join(FILE_NAME))))
        .clone()
}

/// Make `dir` the config launches read capabilities from and the one whose
/// `defaultModel` applies process-wide, then load it.
pub fn install(dir: &Path) -> Arc<ModelConfig> {
    let config = for_dir(dir);
    *ACTIVE.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(config.clone());
    sync_defaults(&config.current().config);
    config
}

/// The installed config, if any.
pub fn active() -> Option<Arc<ModelConfig>> {
    ACTIVE
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The current snapshot of `dir`'s config. When `dir` is the installed one the
/// per-harness defaults are re-synced from it.
pub fn snapshot_for_dir(dir: &Path) -> Snapshot {
    let config = for_dir(dir);
    let snapshot = config.current();
    if active().is_some_and(|active| Arc::ptr_eq(&active, &config)) {
        sync_defaults(&snapshot.config);
    }
    snapshot
}

/// The installed config's current snapshot, re-syncing the per-harness defaults.
pub fn active_snapshot() -> Option<Snapshot> {
    let snapshot = active()?.current();
    sync_defaults(&snapshot.config);
    Some(snapshot)
}

fn sync_defaults(config: &ResolvedConfig) {
    for harness in HarnessId::ALL {
        mast_proto::set_default_model_override(harness, config.default_model(harness));
    }
}

/// The installed file's capability flags for a launch of `model`.
pub fn capabilities(harness: HarnessId, model: &str) -> Option<ModelCapabilities> {
    active_snapshot()?
        .config
        .capabilities(harness, model)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mast_proto::HarnessId::{ClaudeCode, Codex};

    fn model(id: &str, label: &str) -> Model {
        Model {
            id: id.into(),
            label: label.into(),
            description: Some("built-in".into()),
            reasoning_levels: vec![ReasoningLevel::Low],
            options: vec![],
        }
    }

    const HAIKU_FILE: &str = r#"{
      "format": "mast.models/v1",
      "harnesses": {
        "claude-code": {
          "defaultModel": "claude-haiku-5-5",
          "models": [
            {"id": "claude-haiku-5-5", "label": "Haiku 5.5 (file)",
             "reasoningLevels": ["low", "xhigh"],
             "capabilities": {"xhighNative": true, "contextWindowSuffix": false}},
            {"id": "gateway/new", "label": "New"}
          ]
        }
      }
    }"#;

    #[test]
    fn file_overrides_builtins_field_by_field_and_appends_new_ids() {
        let config = parse(HAIKU_FILE.as_bytes()).unwrap();
        let models = config.apply(ClaudeCode, vec![model("claude-haiku-5-5", "Haiku"), model("keep", "Keep")]);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].label, "Haiku 5.5 (file)");
        assert_eq!(models[0].description.as_deref(), Some("built-in"));
        assert_eq!(models[0].reasoning_levels, [ReasoningLevel::Low, ReasoningLevel::XHigh]);
        assert_eq!(models[1], model("keep", "Keep"));
        assert_eq!(models[2].id, "gateway/new");
        assert_eq!(models[2].label, "New");
        assert!(models[2].reasoning_levels.is_empty());
        // Other harnesses are untouched.
        assert_eq!(config.apply(Codex, vec![model("a", "A")]), vec![model("a", "A")]);
    }

    #[test]
    fn capabilities_and_default_are_read_by_harness_and_model() {
        let config = parse(HAIKU_FILE.as_bytes()).unwrap();
        let caps = config.capabilities(ClaudeCode, "claude-haiku-5-5[1m]").unwrap();
        assert_eq!(caps.xhigh_native, Some(true));
        assert_eq!(caps.context_window_suffix, Some(false));
        assert!(config.capabilities(ClaudeCode, "gateway/new").is_none());
        assert!(config.capabilities(Codex, "claude-haiku-5-5").is_none());
        assert_eq!(config.default_model(ClaudeCode), Some("claude-haiku-5-5"));
        assert_eq!(config.default_model(Codex), None);
    }

    #[test]
    fn invalid_entries_are_named_by_path_and_reject_the_file() {
        let errors = parse(
            br#"{"format":"mast.models/v1","harnesses":{
              "claude-code":{"models":[
                {"id":"ok"},
                {"id":"bad","apiKey":"x"},
                {"id":"ok"},
                {"id":"opt","options":[{"id":"w","label":"W","choices":[{"id":"a","label":"A"}],"defaultChoice":"z"}]}
              ]},
              "nope":{}}}"#,
        )
        .unwrap_err();
        let all = errors.join("\n");
        assert!(all.contains("harnesses.claude-code.models[1] (bad)"), "{all}");
        assert!(all.contains("apiKey"), "{all}");
        assert!(all.contains("harnesses.claude-code.models[2] (ok): duplicate model id"), "{all}");
        assert!(all.contains("models[3] (opt): options[0].defaultChoice"), "{all}");
        assert!(all.contains("harnesses.nope: unknown harness"), "{all}");
        assert!(parse(b"{").is_err());
        assert!(parse(br#"{"format":"mast.models/v2"}"#).unwrap_err()[0].contains("unsupported"));
        assert!(parse(br#"{"harnesses":{}}"#).unwrap_err()[0].contains("format: missing"));
    }

    #[test]
    fn absent_file_is_the_builtin_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let config = ModelConfig::new(dir.path().join(FILE_NAME));
        let snapshot = config.current();
        assert!(snapshot.errors.is_empty());
        assert_eq!(
            snapshot.config.apply(ClaudeCode, vec![model("a", "A")]),
            vec![model("a", "A")]
        );
        assert!(!dir.path().join(STATUS_FILE_NAME).exists());
    }

    #[test]
    fn edits_apply_on_next_read_and_a_bad_edit_keeps_the_last_valid_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let config = ModelConfig::new(path.clone());
        std::fs::write(&path, HAIKU_FILE).unwrap();
        let first = config.current();
        assert!(first.errors.is_empty());
        assert_eq!(first.config.default_model(ClaudeCode), Some("claude-haiku-5-5"));
        // Same bytes: the same Arc, no reparse.
        assert!(Arc::ptr_eq(&first.config, &config.current().config));

        std::fs::write(&path, r#"{"format":"mast.models/v1","harnesses":{"claude-code":{"models":[{"id":""}]}}}"#).unwrap();
        let bad = config.current();
        assert!(bad.errors[0].contains("harnesses.claude-code.models[0]"));
        assert!(Arc::ptr_eq(&first.config, &bad.config));
        let status = std::fs::read_to_string(dir.path().join(STATUS_FILE_NAME)).unwrap();
        assert!(status.contains("\"valid\": false"), "{status}");

        std::fs::write(&path, r#"{"format":"mast.models/v1","harnesses":{"claude-code":{"defaultModel":"other"}}}"#).unwrap();
        let fixed = config.current();
        assert!(fixed.errors.is_empty());
        assert_eq!(fixed.config.default_model(ClaudeCode), Some("other"));

        std::fs::remove_file(&path).unwrap();
        let gone = config.current();
        assert!(gone.errors.is_empty());
        assert_eq!(gone.config.default_model(ClaudeCode), None);
        assert!(!dir.path().join(STATUS_FILE_NAME).exists());
    }

    #[test]
    fn an_empty_file_is_invalid_and_keeps_the_last_valid_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let config = ModelConfig::new(path.clone());
        std::fs::write(&path, HAIKU_FILE).unwrap();
        let good = config.current();
        std::fs::write(&path, "").unwrap();
        let empty = config.current();
        assert_eq!(empty.errors.len(), 1);
        assert!(Arc::ptr_eq(&good.config, &empty.config));
    }

    #[test]
    fn a_transient_read_error_does_not_stick_when_the_same_bytes_return() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let config = ModelConfig::new(path.clone());
        std::fs::write(&path, HAIKU_FILE).unwrap();
        let good = config.current();
        // A directory at the path reads as an error that is not "not found".
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let unreadable = config.current();
        assert_eq!(unreadable.errors.len(), 1);
        assert!(Arc::ptr_eq(&good.config, &unreadable.config));
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, HAIKU_FILE).unwrap();
        let back = config.current();
        assert!(back.errors.is_empty());
        assert_eq!(*back.config, *good.config);
    }

    #[test]
    fn an_invalid_file_after_a_delete_leaves_the_builtins_not_the_old_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let config = ModelConfig::new(path.clone());
        std::fs::write(&path, HAIKU_FILE).unwrap();
        assert_eq!(config.current().config.default_model(ClaudeCode), Some("claude-haiku-5-5"));
        std::fs::remove_file(&path).unwrap();
        config.current();
        std::fs::write(&path, "not json").unwrap();
        let snapshot = config.current();
        assert_eq!(snapshot.errors.len(), 1);
        assert_eq!(snapshot.config.default_model(ClaudeCode), None);
    }

    #[test]
    fn a_file_that_was_never_valid_leaves_the_builtins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "not json").unwrap();
        let snapshot = ModelConfig::new(path).current();
        assert_eq!(snapshot.errors.len(), 1);
        assert_eq!(
            snapshot.config.apply(ClaudeCode, vec![model("a", "A")]),
            vec![model("a", "A")]
        );
    }
}
