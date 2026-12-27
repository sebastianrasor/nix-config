//! CLI entrypoint for `agy-ws`.

use std::io;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use agy_ws::hook::run_hook_io;
use agy_ws::pool::{
    ConversationId, PoolConfig, PoolStatusReport, ReleaseMode, RepoName, WorkspacePool,
};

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
        repo: RepoName,
        /// Antigravity conversation ID.
        #[arg(long)]
        conv: ConversationId,
    },
    /// Release a leased jj workspace back to the pool.
    Release {
        /// Canonical repo directory name.
        repo: RepoName,
        /// Antigravity conversation ID.
        #[arg(long)]
        conv: ConversationId,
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
        repo: Option<RepoName>,
        /// Number of warm clean slots to keep per repo.
        #[arg(long, default_value_t = 2)]
        keep: usize,
    },
    /// Antigravity lifecycle hook entrypoint (reads JSON on stdin).
    Hook,
}

fn print_status(report: &PoolStatusReport, as_json: bool) -> ExitCode {
    if as_json {
        return match serde_json::to_string_pretty(report) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    if report.repos.is_empty() {
        println!(
            "No canonical jj repositories found under {}",
            report.root.display()
        );
        return ExitCode::SUCCESS;
    }

    for (repo, info) in &report.repos {
        println!("{repo} ({}):", info.canonical_path.display());
        if info.slots.is_empty() {
            println!("  (no pooled slots yet)");
            continue;
        }
        for slot in &info.slots {
            let owner = slot
                .conversation_id
                .as_ref()
                .map_or("unleased", ConversationId::as_str);
            let stale = if slot.stale { " [stale]" } else { "" };
            println!(
                "  slot-{} ({}): state={} owner={owner}{stale} path={}",
                slot.slot,
                slot.workspace_name,
                slot.state,
                slot.path.display()
            );
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let pool = WorkspacePool::new(PoolConfig::from_env());

    match cli.command {
        Commands::Hook => {
            let _ = run_hook_io(io::stdin().lock(), io::stdout().lock(), &pool);
            ExitCode::SUCCESS
        }
        Commands::Claim { repo, conv } => match pool.claim(&repo, &conv) {
            Ok(lease) => {
                println!("{}", lease.path.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Release { repo, conv, force } => {
            let mode = if force {
                ReleaseMode::Force
            } else {
                ReleaseMode::IfClean
            };
            match pool.release(&repo, &conv, mode) {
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
        Commands::Status { json: as_json } => print_status(&pool.status(), as_json),
        Commands::Prune { repo, keep } => match pool.prune(repo.as_ref(), keep) {
            Ok(removed) => {
                if removed.is_empty() {
                    println!("nothing to prune");
                } else {
                    for path in removed {
                        println!("pruned {}", path.display());
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
    }
}
