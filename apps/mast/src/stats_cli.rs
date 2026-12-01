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
