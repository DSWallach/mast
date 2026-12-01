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
    let device_id = device_id.trim();
    // The ledger is read-only and lives beside the other stores of the profile.
    let ledger = mast_engine::analytics::ledger::read_ledger(&profile_dir, device_id)
        .context("read the outcomes ledger")?;
    let (outcomes, gaps) = match ledger {
        Some(ledger) => (Some(ledger.outcomes), ledger.gaps),
        None => (None, Vec::new()),
    };
    mast_engine::analytics::export::export_local_with_gaps(
        &output,
        device_id,
        &profile_dir.join("docs.sqlite3"),
        &profile_dir.join("token-usage.sqlite3"),
        outcomes,
        gaps,
    )
}
