use std::{num::NonZeroUsize, path::PathBuf, process::ExitCode};

use anyhow::Result;
use clap::Parser;
use esphome_builder::{
    build::{RunConfig, run},
    types::{BaseUrl, DeviceName, TargetSelection},
};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "esphome-builder",
    about = "Reproducibly compile ESPHome firmware and publish OTA manifests"
)]
struct Cli {
    #[arg(long)]
    config_dir: PathBuf,

    #[arg(long)]
    secrets_file: PathBuf,

    #[arg(long)]
    token_file: PathBuf,

    #[arg(long)]
    base_url: BaseUrl,

    #[arg(long)]
    output_dir: PathBuf,

    #[arg(long)]
    work_dir: PathBuf,

    #[arg(long = "device")]
    devices: Vec<DeviceName>,

    #[arg(long)]
    jobs: Option<NonZeroUsize>,

    #[arg(long, env = "ESPHOME_BIN", default_value = "esphome")]
    esphome_bin: PathBuf,

    #[arg(long, env = "ESPHOME_CA_CERT_PATH")]
    ca_cert_path: PathBuf,

    #[arg(long, env = "ESPHOME_EMPORIA_VUE_COMPONENTS_DIR")]
    emporia_vue_components_dir: PathBuf,

    #[arg(long, env = "ESPHOME_TOOLCHAIN_ID")]
    toolchain_id: String,
}

fn try_main() -> Result<()> {
    let cli = Cli::parse();
    let selection = if cli.devices.is_empty() {
        TargetSelection::All
    } else {
        TargetSelection::Only(cli.devices)
    };
    let summary = run(&RunConfig {
        config_dir: cli.config_dir,
        secrets_file: cli.secrets_file,
        token_file: cli.token_file,
        base_url: cli.base_url,
        output_dir: cli.output_dir,
        work_dir: cli.work_dir,
        esphome_bin: cli.esphome_bin,
        ca_cert_path: cli.ca_cert_path,
        emporia_vue_components_dir: cli.emporia_vue_components_dir,
        toolchain_id: cli.toolchain_id,
        selection,
        jobs: cli.jobs,
    })?;
    tracing::info!(
        published = summary.published.len(),
        skipped = summary.skipped.len(),
        "fleet build complete"
    );
    Ok(())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    if let Err(err) = try_main() {
        tracing::error!(error = format_args!("{err:#}"), "fleet build failed");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
