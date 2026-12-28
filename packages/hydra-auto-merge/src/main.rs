//! CLI entrypoint for `hydra-auto-merge`.

use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use clap::Parser;
use url::Url;

use hydra_auto_merge::git::{GitHubAppConfig, GitRemote, verify_pr_commit};
use hydra_auto_merge::github::{DEFAULT_API_BASE, GitHubClient, Repo};
use hydra_auto_merge::merge::{AutoMerger, MergeConfig};

#[derive(Debug, Parser)]
#[command(
    name = "hydra-auto-merge",
    about = "Auto-fast-forward YubiKey-signed single-commit PRs after Hydra CI passes"
)]
struct Cli {
    #[arg(long, default_value = "sebastianrasor/nix-config")]
    repo: Repo,
    #[arg(long, default_value = "main")]
    base: String,
    #[arg(long, default_value = "ci/hydra:required")]
    required_context: String,
    #[arg(long)]
    allowed_signers: PathBuf,
    #[arg(long, default_value = "20")]
    poll_interval: NonZeroU64,
    #[command(flatten)]
    github_app: GitHubAppConfig,
    #[arg(long, default_value = DEFAULT_API_BASE)]
    api_base: Url,
    #[arg(long)]
    once: bool,
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let client = GitHubClient::new(&cli.api_base, cli.repo)?;
    let github_app = cli.github_app;
    let allowed_signers = cli.allowed_signers;
    let config = MergeConfig {
        base: cli.base,
        required_context: cli.required_context,
        poll_interval: Duration::from_secs(cli.poll_interval.get()),
        github_app_dir: github_app.github_app_dir.clone(),
        once: cli.once,
    };
    let mut merger = AutoMerger::new(config, client, |req| {
        verify_pr_commit(req, &allowed_signers, GitRemote::GitHub)
    });
    merger.run_loop(|| github_app.fetch_token(), thread::sleep)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %format_args!("{err:#}"), "hydra-auto-merge failed");
            ExitCode::FAILURE
        }
    }
}
