//! CLI entrypoint for `agy-ws`.

use std::process::ExitCode;

use clap::{Parser, Subcommand};

use agy_ws::hook::run_hook_stdin;
use agy_ws::pool::{PoolConfig, claim_workspace, pool_status, prune_workspaces, release_workspace};

#[derive(Debug, Parser)]
#[command(
    name = "agy-ws",
    about = "Manage pooled Jujutsu workspaces for concurrent Antigravity sessions."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Claim an isolated jj workspace for a conversation.
    Claim {
        /// Canonical repo directory name under the workspace root (e.g. nix-config).
        repo: String,
        /// Antigravity conversation ID.
        #[arg(long)]
        conv: String,
    },
    /// Release a leased jj workspace back to the pool.
    Release {
        /// Canonical repo directory name.
        repo: String,
        /// Antigravity conversation ID.
        #[arg(long)]
        conv: String,
        /// Release even if working copy is dirty.
        #[arg(long)]
        force: bool,
    },
    /// Show pooled workspaces and active leases.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Forget and remove excess clean unleased slots.
    Prune {
        /// Limit pruning to one repo.
        #[arg(long)]
        repo: Option<String>,
        /// Number of warm clean slots to keep per repo.
        #[arg(long, default_value_t = 2)]
        keep: usize,
    },
    /// Antigravity lifecycle hook entrypoint (reads JSON on stdin).
    Hook,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = PoolConfig::from_env();

    match cli.command {
        Commands::Hook => {
            let code = run_hook_stdin(&config);
            if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Commands::Claim { repo, conv } => match claim_workspace(&config, &repo, &conv, None) {
            Ok(lease) => {
                println!("{}", lease.path);
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Release { repo, conv, force } => {
            match release_workspace(&config, &repo, &conv, force, false) {
                Ok(true) => {
                    println!("released {repo} lease for {conv}");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    println!("no active {repo} lease for {conv}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Status { json: as_json } => {
            let report = pool_status(&config, None);
            if as_json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => {
                        println!("{text}");
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("error: {err}");
                        ExitCode::FAILURE
                    }
                }
            } else if report.repos.is_empty() {
                println!("No canonical jj repositories found under {}", report.root);
                ExitCode::SUCCESS
            } else {
                for (repo, info) in &report.repos {
                    println!("{repo} ({}):", info.canonical_path);
                    if info.slots.is_empty() {
                        println!("  (no pooled slots yet)");
                        continue;
                    }
                    for slot in &info.slots {
                        let owner = slot.conversation_id.as_deref().unwrap_or("unleased");
                        let stale = if slot.stale { " [stale]" } else { "" };
                        println!(
                            "  slot-{} ({}): state={} owner={owner}{stale} path={}",
                            slot.slot, slot.workspace_name, slot.state, slot.path
                        );
                    }
                }
                ExitCode::SUCCESS
            }
        }
        Commands::Prune { repo, keep } => {
            match prune_workspaces(&config, repo.as_deref(), keep, None) {
                Ok(removed) => {
                    if removed.is_empty() {
                        println!("nothing to prune");
                    } else {
                        for path in removed {
                            println!("pruned {path}");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
