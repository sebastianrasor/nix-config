//! Idempotently reconcile Pocket ID users, groups, and OIDC clients via the admin API.

mod client;
mod model;
mod reconcile;
mod state;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use fs_err as fs;
use tracing::error;
use tracing_subscriber::EnvFilter;
use url::Url;

use crate::client::PocketId;
use crate::model::{ProvisionConfig, Secret, StateChange};

#[derive(Debug, Parser)]
#[command(
    name = "pocket-id-provision",
    about = "Idempotently reconcile Pocket ID users, groups, and OIDC clients via the admin API"
)]
struct Cli {
    /// Base URL of the Pocket ID HTTP server (for example `http://127.0.0.1:1411`).
    #[arg(long)]
    base_url: Url,
    /// Path to the JSON desired-state configuration.
    #[arg(long)]
    config: PathBuf,
    /// Path to the JSON reconciler state file tracking client secret hashes and IDs.
    #[arg(long)]
    state_file: PathBuf,
    /// Directory containing credential files (defaults to `$CREDENTIALS_DIRECTORY`).
    #[arg(long, env = "CREDENTIALS_DIRECTORY")]
    credentials_dir: PathBuf,
    /// Credential filename holding the static admin API key.
    #[arg(long, default_value = "staticApiKey")]
    api_key_credential: String,
    /// Maximum seconds to wait for `/healthz` readiness.
    #[arg(long, default_value_t = 30)]
    wait_seconds: u64,
}

fn run(cli: &Cli) -> Result<()> {
    let api_key = Secret::from_credential(&cli.credentials_dir, &cli.api_key_credential)?;
    let config_raw = fs::read_to_string(&cli.config)?;
    let config: ProvisionConfig = serde_json::from_str(&config_raw)
        .with_context(|| format!("failed to parse config {}", cli.config.display()))?;

    let api = PocketId::connect(cli.base_url.clone(), api_key)?;
    api.wait_until_ready(Duration::from_secs(cli.wait_seconds))?;

    let mut current_state = state::load(&cli.state_file)?;
    if matches!(
        reconcile::reconcile(&api, &config, &cli.credentials_dir, &mut current_state)?,
        StateChange::Modified
    ) {
        state::save(&cli.state_file, &current_state)?;
    }

    Ok(())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    if let Err(err) = run(&cli) {
        error!(error = %format!("{err:#}"), "pocket-id-provision failed");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
