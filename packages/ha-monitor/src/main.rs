//! Command-line entry point for `ha-monitor`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::bail;
use clap::{Parser, Subcommand, ValueEnum};
use tracing::error;
use tracing_subscriber::EnvFilter;

use ha_monitor::config::MonitorConfig;
use ha_monitor::daemon::{run_audit, run_baseline_review, run_daemon};
use ha_monitor::ops::query_daemon_status;
use ha_monitor::tier2::sync_readonly_mcp_config;

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the live event daemon
    Run,
    /// Execute a scheduled deep audit
    Audit,
    /// Review staged baseline notes
    ReviewNotes {
        /// Force review-notes even if staged notes are unchanged since the last review
        #[arg(long)]
        force: bool,
    },
    /// Sync read-only MCP config
    SyncMcp,
    /// Query live status from the running daemon
    Status {
        /// Output status as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "SCREAMING_SNAKE_CASE")]
enum LogLevel {
    Debug,
    Info,
    #[value(alias = "WARN")]
    Warning,
    Error,
}

impl LogLevel {
    const fn as_filter_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "ha-monitor",
    about = "Two-tier event-driven Home Assistant anomaly monitor",
    version
)]
struct Cli {
    /// Command to run
    #[command(subcommand)]
    command: Command,

    /// Logging verbosity level (overridden by `RUST_LOG` when set)
    #[arg(long = "log-level", default_value = "INFO", value_enum, global = true)]
    log_level: LogLevel,
}

async fn dispatch(cli: Cli) -> anyhow::Result<()> {
    if let Command::Status { json } = cli.command {
        let monitor_dir = std::env::var_os("HA_MONITOR_DIR").map_or_else(
            || PathBuf::from("/var/lib/antigravity/home/ha-monitor"),
            PathBuf::from,
        );
        let sock = monitor_dir.join("data").join("ha-monitor.sock");
        let status = query_daemon_status(&sock).await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&status)?);
        } else {
            print!("{status}");
        }
        return Ok(());
    }

    let config = MonitorConfig::from_env()?;
    match cli.command {
        Command::SyncMcp => {
            if !sync_readonly_mcp_config(
                &config.global_mcp_config_file,
                config.workspace_mcp_config_file(),
            )? {
                bail!(
                    "Global MCP config at {} did not contain ha-mcp",
                    config.global_mcp_config_file.display()
                );
            }
        }
        Command::Audit => run_audit(&config).await?,
        Command::ReviewNotes { force } => run_baseline_review(&config, force).await?,
        Command::Run => run_daemon(&config).await?,
        Command::Status { .. } => unreachable!(),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(cli.log_level.as_filter_str()));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .init();

    ha_monitor::install_crypto_provider();

    match dispatch(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = %err, "ha-monitor failed");
            ExitCode::FAILURE
        }
    }
}
