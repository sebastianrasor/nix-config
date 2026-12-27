//! CLI entrypoint for `hydra-deploy`.

use std::fmt::Display;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use hydra_deploy::format::{
    DEFAULT_API_BASE, DEFAULT_GITHUB_APP_DIR, DEFAULT_QUEUED_TIMEOUT_SECONDS, DEFAULT_REPO,
    current_epoch_secs,
};
use hydra_deploy::github::{GitHubClient, TokenProvider};
use hydra_deploy::nats::NatsKvClient;
use hydra_deploy::notify::{GitCommitVerifier, HttpHydraFetcher, NotifyConfig, run_notify};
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
    api_base: String,
    #[arg(long, default_value = DEFAULT_GITHUB_APP_DIR)]
    github_app_dir: String,
    #[arg(long)]
    app_id: Option<String>,
    #[arg(long)]
    installation_id: Option<String>,
    #[arg(long)]
    private_key: Option<String>,
}

impl GitHubAppArgs {
    fn into_client(self) -> Result<(String, GitHubClient<TokenProvider>), impl Display> {
        let provider = TokenProvider {
            github_app_dir: self.github_app_dir,
            app_id: self.app_id,
            installation_id: self.installation_id,
            private_key: self.private_key,
        };
        GitHubClient::new(provider, &self.api_base).map(|client| (self.repo, client))
    }
}

#[derive(Debug, Args)]
struct NotifyArgs {
    #[command(flatten)]
    github: GitHubAppArgs,
    #[arg(long)]
    hydra_json: Option<PathBuf>,
    #[arg(long)]
    hydra_api: String,
    #[arg(long)]
    hydra_url: String,
    #[arg(long)]
    nats_url: String,
    #[arg(long)]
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
    hydra_url: String,
    #[arg(long)]
    nats_url: String,
    #[arg(long, default_value_t = DEFAULT_QUEUED_TIMEOUT_SECONDS)]
    queued_timeout: u64,
    #[arg(long)]
    deploy_logs_url: Option<String>,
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

fn exit_from(result: Result<i32, impl Display>) -> ExitCode {
    match result {
        Ok(0) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Intentionally use ring (matching async-nats) to avoid aws-lc-sys / CMake build deps.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let emit_stdout = |msg: &str| println!("{msg}");
    let emit_stderr = |msg: &str| eprintln!("{msg}");

    match Cli::parse().command {
        Commands::Notify(args) => {
            let Some(hydra_json_path) = args.hydra_json.or_else(|| {
                std::env::var_os("HYDRA_JSON")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            }) else {
                eprintln!("hydra-deploy notify: HYDRA_JSON or --hydra-json is required");
                return ExitCode::FAILURE;
            };
            let (repo, gh) = match args.github.into_client() {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let fetcher = match HttpHydraFetcher::new() {
                Ok(fetcher) => fetcher,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let nats = NatsKvClient::new(args.nats_url);
            let cfg = NotifyConfig {
                hydra_json_path,
                hydra_api: args.hydra_api,
                hydra_url: args.hydra_url,
                repo,
                verify_signature: !args.no_verify_signature,
                allowed_signers: args.allowed_signers,
                runlog_uuid_override: args.runlog_uuid,
                clone_url: None,
            };
            exit_from(
                run_notify(
                    &cfg,
                    &nats,
                    &gh,
                    &fetcher,
                    &GitCommitVerifier,
                    &current_epoch_secs,
                    &emit_stdout,
                    &emit_stderr,
                )
                .await,
            )
        }
        Commands::Status(args) => {
            let (repo, gh) = match args.github.into_client() {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let nats = NatsKvClient::new(args.nats_url);
            let cfg = StatusConfig {
                repo,
                hydra_url: args.hydra_url,
                queued_timeout: args.queued_timeout,
                deploy_logs_url: args.deploy_logs_url,
                log_server_listen: args.log_server_listen,
            };
            exit_from(run_status_daemon(&cfg, &nats, &gh, &emit_stdout).await)
        }
    }
}
