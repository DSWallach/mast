use std::path::PathBuf;

use clap::ValueEnum;
use mast_engine::{
    Engine, EngineConfig, WorkspaceScope, analytics::report::compare_bundles,
    model_fit::read_model_stats, profile::EngineProfile,
};

#[derive(Clone, Debug, ValueEnum)]
pub(crate) enum StatsFormat {
    Json,
}

pub(crate) async fn run(
    config: EngineConfig,
    format: StatsFormat,
    bundles: Vec<PathBuf>,
) -> anyhow::Result<()> {
    if !bundles.is_empty() {
        // Bundles are self-contained, so no auth or profile is resolved.
        let report = compare_bundles(&bundles)?;
        return print(&format, &report);
    }
    let auth = Engine::build_auth(&config).await;
    let scope = Engine::initial_workspace_scope(&auth);
    let store = match scope {
        WorkspaceScope::Local => EngineProfile::local_store_root(&config.data_dir),
        _ => Engine::resolve_profile(&config, &auth, scope)?
            .ok_or_else(|| anyhow::anyhow!("Select a Mast workspace to read model statistics"))?
            .store_root()
            .to_path_buf(),
    };
    print(&format, &read_model_stats(&store)?)
}

fn print(format: &StatsFormat, value: &impl serde::Serialize) -> anyhow::Result<()> {
    match format {
        StatsFormat::Json => println!("{}", serde_json::to_string_pretty(value)?),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_are_compared_offline_before_any_auth_or_profile_is_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("never-created");
        let config = EngineConfig {
            data_dir: data_dir.clone(),
            edge_url: "http://127.0.0.1:9".into(),
            edge_token: None,
            ipc_port: 0,
            default_harness: mast_engine::HarnessId::Mock,
            org_id: None,
            workos_client_id: Some("client".into()),
        };
        let missing = tmp.path().join("no-such-bundle");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let error = runtime.block_on(run(config, StatsFormat::Json, vec![missing])).unwrap_err();
        // The failure is the bundle read itself, so the bundle branch ran, and the
        // auth and profile path (which needs the data dir) never did.
        let io = error.downcast_ref::<std::io::Error>().expect("a bundle read error");
        assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
        assert!(!data_dir.exists(), "no auth or profile state is created for a bundle comparison");
    }
}
