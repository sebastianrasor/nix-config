//! CLI entrypoint for `hydra-auto-merge`.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use clap::Parser;

use hydra_auto_merge::git::{fetch_app_token, verify_pr_commit};
use hydra_auto_merge::github::{DEFAULT_API_BASE, GitHubClient};
use hydra_auto_merge::merge::{LoopConfig, PollState, run_loop, run_once};

#[derive(Debug, Parser)]
#[command(
    name = "hydra-auto-merge",
    about = "Auto-fast-forward YubiKey-signed single-commit PRs after Hydra CI passes"
)]
struct Cli {
    #[arg(long, default_value = "sebastianrasor/nix-config")]
    repo: String,

    #[arg(long, default_value = "main")]
    base: String,

    #[arg(long, default_value = "ci/hydra:required")]
    required_context: String,

    #[arg(long)]
    allowed_signers: PathBuf,

    #[arg(long, default_value_t = 20)]
    poll_interval: u64,

    #[arg(long, default_value = "/var/lib/hydra/github-app")]
    github_app_dir: PathBuf,

    #[arg(long)]
    app_id: Option<String>,

    #[arg(long)]
    installation_id: Option<String>,

    #[arg(long)]
    private_key: Option<String>,

    #[arg(long, default_value = DEFAULT_API_BASE)]
    api_base: String,

    #[arg(long)]
    once: bool,
}

fn write_line_flushed(mut stream: impl Write, line: &str) {
    let _ = writeln!(stream, "{line}");
    let _ = stream.flush();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = LoopConfig {
        repo: cli.repo,
        base: cli.base,
        required_context: cli.required_context,
        allowed_signers: cli.allowed_signers,
        poll_interval: cli.poll_interval,
        github_app_dir: cli.github_app_dir,
        once: cli.once,
    };
    let mut state = PollState::new();

    run_loop(
        &config,
        &mut state,
        || {
            fetch_app_token(
                &config.github_app_dir,
                cli.app_id.as_deref(),
                cli.installation_id.as_deref(),
                cli.private_key.as_deref(),
            )
        },
        |token, state, run_config| {
            let client = GitHubClient::new(token, &cli.api_base);
            run_once(&client, state, run_config, verify_pr_commit, |msg| {
                write_line_flushed(io::stdout().lock(), msg);
            })
        },
        |msg| write_line_flushed(io::stdout().lock(), msg),
        |msg| write_line_flushed(io::stderr().lock(), msg),
        thread::sleep,
    );

    ExitCode::SUCCESS
}
