//! Persist only successful live catalogs, partitioned by credential/binary context.
use mast_harness::{
    CatalogFailure, CatalogFailureCode, Harness, HarnessError, ModelCatalog, ModelContext,
};
use mast_proto::Model;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize)]
struct Saved {
    schema_version: u32,
    fetched_at: u64,
    binary_version: Option<String>,
    catalog: Vec<Model>,
}

fn location(root: &Path, harness: &dyn Harness, context: &ModelContext) -> PathBuf {
    let id = serde_json::to_value(harness.id()).unwrap();
    root.join("model-catalogs")
        .join(id.as_str().unwrap())
        .join(format!("{}.json", context.hash))
}
fn read(path: &Path, context: &ModelContext) -> Option<Vec<Model>> {
    let saved: Saved = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (saved.schema_version == 1
        && saved.binary_version == context.binary_version
        && !saved.catalog.is_empty())
    .then_some(saved.catalog)
}
fn save(path: &Path, context: &ModelContext, models: &[Model]) -> std::io::Result<()> {
    if models.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    let bytes = serde_json::to_vec(&Saved {
        schema_version: 1,
        fetched_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        binary_version: context.binary_version.clone(),
        catalog: models.to_vec(),
    })?;
    let staging = path.with_extension(format!("{}.partial", uuid::Uuid::new_v4()));
    let result = (|| {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&staging)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&staging, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(staging);
    }
    result
}
fn unchanged(harness: &dyn Harness, context: &ModelContext) -> bool {
    harness
        .model_context()
        .ok()
        .flatten()
        .is_some_and(|now| now.hash == context.hash)
}

/// The catalog last saved to disk for this harness, without discovery.
pub(crate) fn cached(root: &Path, harness: &dyn Harness) -> Option<Vec<Model>> {
    let context = harness.model_context().ok().flatten()?;
    read(&location(root, harness, &context), &context)
}

/// The catalog a launch checks its context window against. A harness known to
/// take a window, or whose saved catalog listed one, is waited for up to
/// `strict_wait` and refuses the launch when its catalog can't be read. Any
/// other harness waits at most `lenient_wait` and, failing that, lists nothing
/// so the launch goes ahead without a window.
pub(crate) async fn window_models(
    root: &Path,
    harness: Arc<dyn Harness>,
    strict_wait: Duration,
    lenient_wait: Duration,
) -> Result<Vec<Model>, String> {
    let strict = crate::model_defaults::always_takes_a_window(harness.id())
        || cached(root, harness.as_ref()).is_some_and(|models| crate::model_defaults::lists_a_window(&models));
    let wait = if strict { strict_wait } else { lenient_wait };
    let read = match tokio::time::timeout(wait, list(root, harness, false)).await {
        Ok(Ok(models)) => return Ok(models),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "the model catalog did not answer in time".into(),
    };
    if strict { Err(read) } else { Ok(Vec::new()) }
}

/// The catalog every consumer sees (picker, Manager worker settings, scheduled
/// tasks, `list_models`, launch validation): built-ins and live discovery with
/// the runtime config file layered on top.
pub(crate) async fn list(
    root: &Path,
    harness: Arc<dyn Harness>,
    force: bool,
) -> Result<Vec<Model>, HarnessError> {
    // The config check reads a small file; keep that off the async workers.
    let dir = root.to_owned();
    let config = tokio::task::spawn_blocking(move || {
        mast_harness::model_config::snapshot_for_dir(&dir).config
    })
    .await
    .ok();
    list_with(root, harness, force, config.as_deref()).await
}

pub(crate) async fn list_with(
    root: &Path,
    harness: Arc<dyn Harness>,
    force: bool,
    config: Option<&mast_harness::model_config::ResolvedConfig>,
) -> Result<Vec<Model>, HarnessError> {
    let id = harness.id();
    let models = list_resolved(root, harness, force).await?;
    Ok(match config {
        Some(config) => config.apply(id, models),
        None => models,
    })
}

async fn list_resolved(
    root: &Path,
    harness: Arc<dyn Harness>,
    force: bool,
) -> Result<Vec<Model>, HarnessError> {
    let Some(context) = harness.model_context().map_err(|error| {
        let failure = CatalogFailure::from(error);
        tracing::warn!(code = %failure.code, error = %failure, "Model discovery context unavailable");
        HarnessError::from(failure)
    })? else {
        return harness
            .model_catalog(force)
            .await
            .map(|catalog| catalog.models);
    };
    let path = location(root, harness.as_ref(), &context);
    let disk = read(&path, &context);
    // The refresh owns its lifetime; returning disk early must not cancel it.
    let mut refresh = tokio::spawn({
        let harness = harness.clone();
        let context = context.clone();
        let path = path.clone();
        async move {
            let result = harness.model_catalog(force).await;
            if !unchanged(harness.as_ref(), &context) {
                return Err(HarnessError::Protocol(
                    "model discovery context changed; retry".into(),
                ));
            }
            if let Err(error) = &result {
                let code = CatalogFailure::classify(error);
                tracing::warn!(%code, %error, "Model discovery failed");
                if !code.allows_stale() {
                    // A revoked credential must not be resurrected from disk on
                    // the next outage, even if its file contents did not change.
                    if let Err(error) = std::fs::remove_file(&path)
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        tracing::warn!(%error, "Could not retire model catalog");
                    }
                }
            }
            if let Ok(catalog) = &result
                && (catalog.source == "live"
                    || (catalog.source == "cache" && read(&path, &context).is_none()))
                && let Err(error) = save(&path, &context, &catalog.models)
            {
                tracing::warn!(%error, "Could not persist model catalog");
            }
            result
        }
    });
    let result = if disk.is_some() {
        tokio::time::timeout(Duration::from_millis(100), &mut refresh)
            .await
            .ok()
    } else {
        Some(refresh.await)
    };
    if !unchanged(harness.as_ref(), &context) {
        return Err(HarnessError::Protocol(
            "model discovery context changed; retry".into(),
        ));
    }
    let catalog = match result {
        Some(Ok(Ok(catalog))) if !catalog.models.is_empty() => catalog,
        Some(Ok(Err(error))) if !CatalogFailure::classify(&error).allows_stale() => {
            // Claude intentionally offers its manifest even while logged out.
            if harness.id() == mast_proto::HarnessId::ClaudeCode
                && CatalogFailure::classify(&error) == CatalogFailureCode::AuthRequired
            {
                ModelCatalog {
                    models: harness.fallback_models(),
                    source: "static",
                }
            } else {
                return Err(CatalogFailure::from(error).into());
            }
        }
        result => {
            match &result {
                None => tracing::debug!(binary_path = %context.binary_path.display(), binary_version = ?context.binary_version, "Model discovery still refreshing; using saved catalog"),
                Some(Ok(Ok(_))) => tracing::warn!(binary_path = %context.binary_path.display(), binary_version = ?context.binary_version, "Model discovery returned an empty catalog"),
                Some(Ok(Err(error))) => tracing::warn!(%error, binary_path = %context.binary_path.display(), binary_version = ?context.binary_version, "Model discovery unavailable"),
                Some(Err(error)) => tracing::warn!(%error, binary_path = %context.binary_path.display(), binary_version = ?context.binary_version, "Model discovery task failed"),
            }
            match disk {
                Some(models) => ModelCatalog {
                    models,
                    source: "cache",
                },
                None => {
                    let models = harness.fallback_models();
                    if models.is_empty() {
                        return Err(HarnessError::Protocol(
                            "model catalog unavailable; retry".into(),
                        ));
                    }
                    ModelCatalog {
                        models,
                        source: "static",
                    }
                }
            }
        }
    };
    tracing::info!(harness = ?harness.id(), source = catalog.source, binary_path = %context.binary_path.display(), binary_version = ?context.binary_version, model_count = catalog.models.len(), "Model discovery");
    Ok(catalog.models)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context(hash: &str) -> ModelContext {
        ModelContext {
            hash: hash.into(),
            binary_path: "fixture".into(),
            binary_version: Some("1.0.0".into()),
        }
    }
    fn models() -> Vec<Model> {
        vec![Model {
            id: "live".into(),
            label: "Live".into(),
            description: None,
            reasoning_levels: vec![],
            options: vec![],
        }]
    }
    struct Probe {
        account: std::sync::atomic::AtomicUsize,
        fail: std::sync::atomic::AtomicBool,
        delay: std::sync::atomic::AtomicBool,
        forced: std::sync::atomic::AtomicBool,
        cached: std::sync::atomic::AtomicBool,
        failure: std::sync::Mutex<String>,
        harness: mast_proto::HarnessId,
    }
    impl Probe {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                account: 1.into(),
                fail: false.into(),
                delay: false.into(),
                forced: false.into(),
                cached: false.into(),
                failure: std::sync::Mutex::new("offline".into()),
                harness: mast_proto::HarnessId::Codex,
            })
        }
    }
    use std::sync::atomic::Ordering::SeqCst;
    #[async_trait::async_trait]
    impl Harness for Probe {
        fn id(&self) -> mast_proto::HarnessId {
            self.harness
        }
        fn display_name(&self) -> &str {
            "Fixture"
        }
        fn supports_steering(&self) -> bool {
            false
        }
        fn steering_mode(&self) -> mast_proto::SteeringMode {
            mast_proto::SteeringMode::TurnBoundary
        }
        fn reasoning_levels(&self) -> &[mast_proto::ReasoningLevel] {
            &[]
        }
        fn model_context(&self) -> Result<Option<ModelContext>, HarnessError> {
            Ok(Some(context(&self.account.load(SeqCst).to_string())))
        }
        fn fallback_models(&self) -> Vec<Model> {
            let mut rows = models();
            rows[0].id = "static".into();
            rows
        }
        async fn models(&self) -> Result<Vec<Model>, HarnessError> {
            Ok(models())
        }
        async fn model_catalog(&self, force: bool) -> Result<ModelCatalog, HarnessError> {
            self.forced.store(force, SeqCst);
            if self.delay.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if self.fail.load(SeqCst) {
                return Err(HarnessError::Protocol(self.failure.lock().unwrap().clone()));
            }
            Ok(ModelCatalog {
                models: models(),
                source: if self.cached.load(SeqCst) {
                    "cache"
                } else {
                    "live"
                },
            })
        }
        async fn run(
            &self,
            _: mast_proto::RunRequest,
            _: mast_harness::RunControls,
        ) -> Result<
            futures::stream::BoxStream<'static, Result<mast_proto::AgentEvent, HarnessError>>,
            HarnessError,
        > {
            unreachable!()
        }
    }
    fn windowed() -> Vec<Model> {
        let mut rows = models();
        rows[0].options = vec![mast_proto::ModelOption {
            id: "contextWindow".into(),
            label: "Context Window".into(),
            choices: vec![mast_proto::ModelOptionChoice { id: "200k".into(), label: "200K".into() }],
            default_choice: "200k".into(),
        }];
        rows
    }

    /// A harness outside the always-window set (Cursor), probed with `failure`.
    fn cursor_probe(failure: &str) -> Arc<Probe> {
        let mut probe = Probe::new();
        Arc::get_mut(&mut probe).unwrap().harness = mast_proto::HarnessId::Cursor;
        probe.fail.store(true, SeqCst);
        *probe.failure.lock().unwrap() = failure.into();
        probe
    }

    #[tokio::test]
    async fn a_harness_with_a_saved_window_catalog_refuses_when_its_probe_fails() {
        let dir = tempfile::tempdir().unwrap();
        let probe = cursor_probe("not logged in");
        let context = probe.model_context().unwrap().unwrap();
        save(&location(dir.path(), probe.as_ref(), &context), &context, &windowed()).unwrap();
        let wait = Duration::from_secs(60);
        assert!(window_models(dir.path(), probe.clone(), wait, wait).await.is_err());
        // A stale-tolerant failure serves the saved catalog instead.
        let dir = tempfile::tempdir().unwrap();
        let offline = cursor_probe("offline");
        save(&location(dir.path(), offline.as_ref(), &context), &context, &windowed()).unwrap();
        let served = window_models(dir.path(), offline, wait, wait).await.unwrap();
        assert!(crate::model_defaults::lists_a_window(&served));
    }

    #[tokio::test]
    async fn a_harness_with_no_saved_window_catalog_launches_without_one_when_its_probe_fails() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let listed = window_models(dir.path(), cursor_probe("not logged in"), Duration::from_secs(60), Duration::from_secs(2))
            .await
            .unwrap();
        assert!(listed.is_empty());
        assert!(started.elapsed() < Duration::from_secs(3));
        // A slow probe is cut off at the lenient wait for this harness, and at
        // the strict wait for one known to take a window.
        let slow = Probe::new();
        slow.delay.store(true, SeqCst);
        let lenient = Duration::from_millis(20);
        let mut cursor = Probe::new();
        Arc::get_mut(&mut cursor).unwrap().harness = mast_proto::HarnessId::Cursor;
        cursor.delay.store(true, SeqCst);
        assert!(window_models(dir.path(), cursor, Duration::from_secs(60), lenient).await.unwrap().is_empty());
        let error = window_models(dir.path(), slow, lenient, Duration::from_secs(60)).await.unwrap_err();
        assert!(error.contains("did not answer in time"), "{error}");
    }

    #[tokio::test]
    async fn auth_and_missing_binary_failures_retire_disk_instead_of_serving_it() {
        for message in ["not logged in", "spawn ENOENT"] {
            let dir = tempfile::tempdir().unwrap();
            let probe = Probe::new();
            list(dir.path(), probe.clone(), false).await.unwrap();
            probe.fail.store(true, SeqCst);
            *probe.failure.lock().unwrap() = message.into();
            let error = list(dir.path(), probe.clone(), true).await.unwrap_err();
            assert!(!CatalogFailure::classify(&error).allows_stale());
            let context = probe.model_context().unwrap().unwrap();
            assert!(!location(dir.path(), probe.as_ref(), &context).exists());
        }
    }
    #[tokio::test]
    async fn logged_out_claude_uses_curated_rows_instead_of_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut probe = Probe::new();
        Arc::get_mut(&mut probe).unwrap().harness = mast_proto::HarnessId::ClaudeCode;
        list(dir.path(), probe.clone(), false).await.unwrap();
        probe.fail.store(true, SeqCst);
        *probe.failure.lock().unwrap() = "authentication required".into();
        assert_eq!(list(dir.path(), probe, true).await.unwrap()[0].id, "static");
    }

    #[tokio::test]
    async fn config_file_layers_over_every_catalog_path_and_is_never_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let config = mast_harness::model_config::parse(
            br#"{"format":"mast.models/v1","harnesses":{"codex":{"models":[
                {"id":"live","label":"From file"},{"id":"added","label":"Added"}]}}}"#,
        )
        .unwrap();
        let probe = Probe::new();
        let rows = list_with(dir.path(), probe.clone(), false, Some(&config))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "live");
        assert_eq!(rows[0].label, "From file");
        assert_eq!(rows[1].id, "added");
        // The disk cache keeps only the discovered rows, so removing the file
        // restores the unmodified catalog.
        assert_eq!(
            list_with(dir.path(), probe.clone(), false, None).await.unwrap(),
            models()
        );
        // The static fallback path is overlaid too.
        probe.fail.store(true, SeqCst);
        let fallback = list_with(
            tempfile::tempdir().unwrap().path(),
            probe,
            true,
            Some(&config),
        )
        .await
        .unwrap();
        assert!(fallback.iter().any(|m| m.id == "added"));
        assert!(fallback.iter().any(|m| m.id == "static"));
    }

    #[tokio::test]
    async fn successful_memory_catalog_is_saved_if_disk_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe::new();
        probe.cached.store(true, SeqCst);
        assert_eq!(
            list(dir.path(), probe.clone(), false).await.unwrap(),
            models()
        );
        let context = probe.model_context().unwrap().unwrap();
        assert_eq!(
            read(&location(dir.path(), probe.as_ref(), &context), &context),
            Some(models())
        );
    }

    #[tokio::test]
    async fn live_catalog_persists_and_same_context_failure_uses_disk_before_static() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe::new();
        assert_eq!(
            list(dir.path(), probe.clone(), true).await.unwrap(),
            models()
        );
        assert!(probe.forced.load(SeqCst));
        // A fresh harness instance represents an engine restart (no memory cache).
        let restarted = Probe::new();
        restarted.fail.store(true, SeqCst);
        assert_eq!(
            list(dir.path(), restarted.clone(), false).await.unwrap(),
            models()
        );
        restarted.account.store(2, SeqCst);
        assert_eq!(
            list(dir.path(), restarted, false).await.unwrap()[0].id,
            "static"
        );
        assert!(!dir.path().join("model-catalogs/codex/2.json").exists());
    }
    #[tokio::test]
    async fn slow_live_probe_returns_disk_and_finishes_in_background() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe::new();
        let context = probe.model_context().unwrap().unwrap();
        let path = location(dir.path(), probe.as_ref(), &context);
        let mut old = models();
        old[0].id = "old-live".into();
        save(&path, &context, &old).unwrap();
        probe.delay.store(true, SeqCst);
        assert_eq!(list(dir.path(), probe, false).await.unwrap(), old);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(read(&path, &context), Some(models()));
    }
    #[tokio::test]
    async fn account_swap_during_probe_never_publishes_or_persists_old_account() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe::new();
        probe.delay.store(true, SeqCst);
        let swap = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            probe.account.store(2, SeqCst);
        };
        let (result, _) = tokio::join!(list(dir.path(), probe.clone(), false), swap);
        assert!(result.is_err());
        assert!(!dir.path().join("model-catalogs").exists());
    }

    #[test]
    fn saved_catalog_roundtrip_rejects_corrupt_empty_and_future_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");
        let context = context("first");
        assert!(read(&path, &context).is_none());
        save(&path, &context, &models()).unwrap();
        assert_eq!(read(&path, &context), Some(models()));
        let mut wrong = context.clone();
        wrong.binary_version = Some("2.0.0".into());
        assert!(read(&path, &wrong).is_none());
        for value in ["broken".to_owned(), serde_json::json!({"schema_version":2,"fetched_at":0,"binary_version":"1.0.0","catalog":models()}).to_string(), serde_json::json!({"schema_version":1,"fetched_at":0,"binary_version":"1.0.0","catalog":[]}).to_string()] {
            std::fs::write(&path, value).unwrap(); assert!(read(&path, &context).is_none());
        }
    }
}
