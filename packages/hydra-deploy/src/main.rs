//! CLI entrypoint for `hydra-deploy`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use tracing::error;
use tracing_subscriber::EnvFilter;
use url::Url;

use hydra_deploy::format::{
    DEFAULT_API_BASE, DEFAULT_GITHUB_APP_DIR, DEFAULT_QUEUED_TIMEOUT_SECONDS, DEFAULT_REPO,
};
use hydra_deploy::github::{GitHubClient, TokenProvider};
use hydra_deploy::nats::NatsKvClient;
use hydra_deploy::notify::{
    GitCommitVerifier, HttpHydraFetcher, Notifier, NotifyConfig, SignatureVerification,
};
use hydra_deploy::status::{StatusConfig, run_status_daemon};

#[derive(Debug, Parser)]
#[command(
    name = "hydra-deploy",
    about = "Publish NixOS deployments from Hydra to GitHub Deployments and Check Runs via NATS"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Args)]
struct GitHubAppArgs {
    #[arg(long, default_value = DEFAULT_REPO)]
    repo: String,
    #[arg(long, default_value = DEFAULT_API_BASE)]
    api_base: Url,
    #[arg(long, default_value = DEFAULT_GITHUB_APP_DIR)]
    github_app_dir: PathBuf,
    #[arg(long)]
    app_id: Option<String>,
    #[arg(long)]
    installation_id: Option<String>,
    #[arg(long)]
    private_key: Option<PathBuf>,
}

impl GitHubAppArgs {
    fn into_client(self) -> Result<(String, GitHubClient<TokenProvider>)> {
        let provider = TokenProvider {
            github_app_dir: self.github_app_dir,
            app_id: self.app_id,
            installation_id: self.installation_id,
            private_key: self.private_key,
        };
        let client = GitHubClient::new(provider, self.api_base.as_str())?;
        Ok((self.repo, client))
    }
}

fn non_empty_path(raw: &str) -> Result<PathBuf, &'static str> {
    if raw.is_empty() {
        Err("path must not be empty")
    } else {
        Ok(PathBuf::from(raw))
    }
}

#[derive(Debug, Args)]
struct NotifyArgs {
    #[command(flatten)]
    github: GitHubAppArgs,
    #[arg(long, env = "HYDRA_JSON", value_parser = non_empty_path)]
    hydra_json: PathBuf,
    #[arg(long)]
    hydra_api: Url,
    #[arg(long)]
    hydra_url: Url,
    #[arg(long)]
    nats_url: String,
    #[arg(
        long,
        required_unless_present = "no_verify_signature",
        conflicts_with = "no_verify_signature"
    )]
    allowed_signers: Option<PathBuf>,
    #[arg(long)]
    no_verify_signature: bool,
    #[arg(long)]
    runlog_uuid: Option<String>,
}

#[derive(Debug, Args)]
struct StatusArgs {
    #[command(flatten)]
    github: GitHubAppArgs,
    #[arg(long)]
    hydra_url: Url,
    #[arg(long)]
    nats_url: String,
    #[arg(long, default_value_t = DEFAULT_QUEUED_TIMEOUT_SECONDS)]
    queued_timeout: u64,
    #[arg(long)]
    deploy_logs_url: Option<Url>,
    #[arg(long)]
    log_server_listen: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Dispatch deployments from Hydra `RunCommand`.
    Notify(NotifyArgs),
    /// Forward NATS deploy statuses and logs to GitHub.
    Status(StatusArgs),
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Notify(args) => {
            let (repo, gh) = args.github.into_client()?;
            let fetcher = HttpHydraFetcher::new()?;
            let nats = NatsKvClient::new(args.nats_url);
            let signature_verification = if args.no_verify_signature {
                SignatureVerification::Disabled
            } else {
                SignatureVerification::Enabled {
                    allowed_signers: args
                        .allowed_signers
                        .ok_or_else(|| anyhow::anyhow!("--allowed-signers is required"))?,
                    clone_url: None,
                }
            };
            let cfg = NotifyConfig {
                hydra_json_path: args.hydra_json,
                hydra_api: args.hydra_api.as_str().to_owned(),
                hydra_url: args.hydra_url.as_str().to_owned(),
                repo,
                signature_verification,
                runlog_uuid_override: args.runlog_uuid,
            };
            Notifier::new(&cfg, &nats, &gh, &fetcher, &GitCommitVerifier)
                .run()
                .await?;
        }
        Commands::Status(args) => {
            let (repo, gh) = args.github.into_client()?;
            let nats = NatsKvClient::new(args.nats_url);
            let cfg = StatusConfig {
                repo,
                hydra_url: args.hydra_url.as_str().to_owned(),
                queued_timeout: args.queued_timeout,
                deploy_logs_url: args.deploy_logs_url.map(|u| u.as_str().to_owned()),
                log_server_listen: args.log_server_listen,
            };
            run_status_daemon(&cfg, &nats, &gh).await?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    #[expect(
        deprecated,
        reason = "intentionally using ring to match async-nats and avoid aws-lc-sys/CMake"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();

    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("{err:#}");
            ExitCode::FAILURE
        }
    }
}
