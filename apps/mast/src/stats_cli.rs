use clap::ValueEnum;
use mast_engine::{
    Engine, EngineConfig, WorkspaceScope, model_fit::read_model_stats, profile::EngineProfile,
};

#[derive(Clone, Debug, ValueEnum)]
pub(crate) enum StatsFormat {
    Json,
}

pub(crate) async fn run(config: EngineConfig, format: StatsFormat) -> anyhow::Result<()> {
    let auth = Engine::build_auth(&config).await;
    let scope = Engine::initial_workspace_scope(&auth);
    let store = match scope {
        WorkspaceScope::Local => EngineProfile::local_store_root(&config.data_dir),
        _ => Engine::resolve_profile(&config, &auth, scope)?
            .ok_or_else(|| anyhow::anyhow!("Select a Mast workspace to read model statistics"))?
            .store_root()
            .to_path_buf(),
    };
    let stats = read_model_stats(&store)?;
    match format {
        StatsFormat::Json => println!("{}", serde_json::to_string_pretty(&stats)?),
    }
    Ok(())
}
