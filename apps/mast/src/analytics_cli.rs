//! Offline analytics dispatch. Profile resolution must not start an engine.
use anyhow::{Context, Result};
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand)]
pub(crate) enum AnalyticsCommand {
    /// Export a versioned bundle from a local profile.
    Export {
        /// Fresh directory where Mast writes the bundle.
        #[arg(long, value_name = "DIR")]
        output: PathBuf,
        /// Existing profile or snapshot directory. Defaults to the local profile.
        #[arg(long, value_name = "DIR")]
        profile_dir: Option<PathBuf>,
    },
}

pub(crate) fn run(command: AnalyticsCommand) -> Result<()> {
    let AnalyticsCommand::Export {
        output,
        profile_dir,
    } = command;
    let (data_dir, _) = crate::paths::data_dir_read_only();
    let profile_dir = profile_dir.unwrap_or_else(|| data_dir.join("profiles").join("local"));
    let device_id =
        std::fs::read_to_string(data_dir.join("device-id")).context("read Mast device identity")?;
    mast_engine::analytics::export::export_local(
        &output,
        device_id.trim(),
        &profile_dir.join("docs.sqlite3"),
        &profile_dir.join("token-usage.sqlite3"),
        // W5-T11 supplies the read-only projection once its ledger lands.
        None,
    )
}
