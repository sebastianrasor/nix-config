//! CLI entrypoint for `github-app-token`.

use std::io;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use github_app_token::{
    CommonArgs, CredentialAction, EnvVars, RunContext, current_epoch_secs, current_uid,
    run_git_credential, run_token,
};

#[derive(Debug, Parser)]
#[command(
    name = "github-app-token",
    about = "Mint and cache short-lived GitHub App installation tokens"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print an installation access token
    Token {
        #[command(flatten)]
        common: CommonArgs,

        /// Exit 0 with empty stdout when credentials are not configured
        #[arg(long)]
        optional: bool,

        /// Bypass cache and mint a fresh token
        #[arg(long)]
        force_refresh: bool,
    },
    #[command(about = "Git credential helper for https://github.com")]
    GitCredential {
        #[command(flatten)]
        common: CommonArgs,

        action: CredentialAction,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env = EnvVars::from_env();
    let ctx = RunContext {
        env: &env,
        uid: current_uid(),
        now: current_epoch_secs(),
    };
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    match cli.command {
        Commands::Token {
            common,
            optional,
            force_refresh,
        } => run_token(
            &common,
            optional,
            force_refresh,
            ctx,
            &mut stdout,
            &mut stderr,
        ),
        Commands::GitCredential { common, action } => run_git_credential(
            action,
            &common,
            ctx,
            io::stdin().lock(),
            &mut stdout,
            &mut stderr,
        ),
    }
}
