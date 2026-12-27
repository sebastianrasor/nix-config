//! Command-line entry point for `ha-monitor`.

use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use tracing::error;
use tracing_subscriber::filter::LevelFilter;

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
    ReviewNotes,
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
    Warning,
    Error,
}

impl LogLevel {
    const fn to_filter(self) -> LevelFilter {
        match self {
            Self::Debug => LevelFilter::DEBUG,
            Self::Info => LevelFilter::INFO,
            Self::Warning => LevelFilter::WARN,
            Self::Error => LevelFilter::ERROR,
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

    /// Force review-notes even if staged notes are unchanged since the last review
    #[arg(long, global = true)]
    force: bool,

    /// Logging verbosity level
    #[arg(long = "log-level", default_value = "INFO", value_enum, global = true)]
    log_level: LogLevel,
}

async fn dispatch(cli: Cli) -> Result<bool, Box<dyn std::error::Error>> {
    if let Command::Status { json } = cli.command {
        let monitor_dir = std::env::var("HA_MONITOR_DIR")
            .unwrap_or_else(|_| "/var/lib/antigravity/home/ha-monitor".to_owned());
        let sock = std::path::PathBuf::from(monitor_dir)
            .join("data")
            .join("ha-monitor.sock");
        let status = query_daemon_status(&sock).await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&status)?);
        } else {
            print!("{status}");
        }
        return Ok(true);
    }

    let config = MonitorConfig::from_env()?;
    Ok(match cli.command {
        Command::SyncMcp => sync_readonly_mcp_config(
            &config.global_mcp_config_file,
            &config.workspace_mcp_config_file(),
        )?,
        Command::Audit => run_audit(&config).await? == 0,
        Command::ReviewNotes => run_baseline_review(&config, cli.force).await? == 0,
        Command::Run => {
            run_daemon(&config).await?;
            true
        }
        Command::Status { .. } => unreachable!(),
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_max_level(cli.log_level.to_filter())
        .with_target(true)
        .init();

    // Explicitly use the ring crypto provider to avoid pulling in aws-lc-sys/cmake in Nix builds.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    match dispatch(cli).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            error!("{err}");
            ExitCode::FAILURE
        }
    }
}
