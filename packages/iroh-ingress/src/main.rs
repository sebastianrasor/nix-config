//! CLI entrypoint for `iroh-ingress`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use iroh_ingress::config::{EdgeConfig, OriginConfig, load_secret_key};
use iroh_ingress::edge::EdgeServer;
use iroh_ingress::origin::run_origin;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "iroh-ingress",
    about = "Unified SNI-routing edge and origin ingress proxy over Iroh multipath QUIC (BBRv3)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the public edge listener (`:80`, `:443`, and Iroh QUIC).
    Edge {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, env = "IROH_INGRESS_SECRET_KEY_FILE")]
        secret_key_file: PathBuf,
    },
    /// Run the origin connector that dials the edge and forwards to the local backend.
    Origin {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, env = "IROH_INGRESS_SECRET_KEY_FILE")]
        secret_key_file: PathBuf,
    },
    /// Validate an edge JSON config file without binding sockets.
    CheckEdge {
        #[arg(long)]
        config: PathBuf,
    },
    /// Validate an origin JSON config file without binding sockets.
    CheckOrigin {
        #[arg(long)]
        config: PathBuf,
    },
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn wait_for_shutdown(token: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            token.cancel();
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    token.cancel();
}

async fn run() -> anyhow::Result<()> {
    match Cli::parse().command {
        Commands::CheckEdge { config } => {
            let _ = EdgeConfig::load(config)?;
            Ok(())
        }
        Commands::CheckOrigin { config } => {
            let _ = OriginConfig::load(config)?;
            Ok(())
        }
        Commands::Edge {
            config,
            secret_key_file,
        } => {
            let cfg = EdgeConfig::load(&config)?;
            let secret_key = load_secret_key(secret_key_file)?;
            let server = EdgeServer::bind(&cfg, secret_key, Some(config)).await?;
            let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]);
            tracing::info!(
                http = ?server.http_addrs(),
                https = ?server.https_addrs(),
                quic = ?server.quic_addrs(),
                "iroh-ingress edge started"
            );
            let shutdown = CancellationToken::new();
            let sig_task = tokio::spawn(wait_for_shutdown(shutdown.clone()));
            let res = server.run(shutdown).await;
            sig_task.abort();
            res
        }
        Commands::Origin {
            config,
            secret_key_file,
        } => {
            let cfg = OriginConfig::load(config)?;
            let secret_key = load_secret_key(secret_key_file)?;
            let shutdown = CancellationToken::new();
            let sig_task = tokio::spawn(wait_for_shutdown(shutdown.clone()));
            let res = run_origin(cfg, secret_key, shutdown, true).await;
            sig_task.abort();
            res
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Match repo convention: use `ring` (no aws-lc-sys / CMake build dependencies).
    #[expect(
        deprecated,
        reason = "rustls ring provider installation keeps aws-lc-sys out of the build"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
    init_tracing();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = format!("{err:#}"), "iroh-ingress exited with error");
            ExitCode::FAILURE
        }
    }
}
