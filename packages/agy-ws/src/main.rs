//! CLI entrypoint for `agy-ws`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, ExitCode};
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::{Parser, Subcommand};

use agy_ws::hook::run_hook_io;
use agy_ws::pool::{
    CanonicalSync, ConversationId, FetchOutcome, FetchPolicy, PoolConfig, PoolStatusReport,
    ReleaseMode, RepoName, RepoSyncReport, WorkspacePool,
};

/// Optional timeout in seconds: treats empty env/flag values as unset, rejects invalid integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OptSeconds(Option<u64>);

impl FromStr for OptSeconds {
    type Err = std::num::ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            Ok(Self(None))
        } else {
            trimmed.parse().map(|secs| Self(Some(secs)))
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "agy-ws",
    about = "Manage pooled Jujutsu workspaces for concurrent Antigravity sessions."
)]
struct Cli {
    /// Workspace root containing canonical jj repositories.
    #[arg(
        long,
        global = true,
        env = "AGY_WS_ROOT",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    root: Option<PathBuf>,
    /// Directory for leases, locks, and hook orientation markers.
    #[arg(
        long,
        global = true,
        env = "AGY_WS_STATE_DIR",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    state_dir: Option<PathBuf>,
    /// Antigravity brain directory used to detect owner activity.
    #[arg(
        long,
        global = true,
        env = "AGY_WS_BRAIN_DIR",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    brain_dir: Option<PathBuf>,
    /// Optional JSON file mapping repository names to untracked relative paths to symlink into slots.
    #[arg(
        long,
        global = true,
        env = "AGY_WS_INCLUDES_FILE",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    includes_file: Option<PathBuf>,
    /// Idle timeout in seconds before a clean lease may be reclaimed.
    #[arg(long, global = true, env = "AGY_WS_STALE_SECONDS")]
    stale_seconds: Option<OptSeconds>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Claim an isolated jj workspace for a conversation.
    Claim {
        repo: RepoName,
        #[arg(long, env = "ANTIGRAVITY_CONVERSATION_ID")]
        conv: ConversationId,
        /// Skip fetching from `origin` before syncing and claiming.
        #[arg(long)]
        no_fetch: bool,
    },
    /// Release a leased jj workspace back to the pool.
    Release {
        repo: RepoName,
        #[arg(long, env = "ANTIGRAVITY_CONVERSATION_ID")]
        conv: ConversationId,
        #[arg(long)]
        force: bool,
    },
    /// Print the path of the active leased workspace for a repository.
    Path {
        repo: RepoName,
        #[arg(long, env = "ANTIGRAVITY_CONVERSATION_ID")]
        conv: ConversationId,
    },
    /// Run a command inside the active leased workspace for a repository.
    Run {
        repo: RepoName,
        #[arg(long, env = "ANTIGRAVITY_CONVERSATION_ID")]
        conv: ConversationId,
        /// Command and arguments to execute inside the leased workspace.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Fetch from `origin` and fast-forward clean canonical checkouts.
    Sync {
        #[arg(long)]
        repo: Option<RepoName>,
        /// Skip fetching from `origin`; only fast-forward clean canonical checkouts.
        #[arg(long)]
        no_fetch: bool,
    },
    /// Show pooled workspaces and active leases.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Forget and remove excess clean unleased slots.
    Prune {
        #[arg(long)]
        repo: Option<RepoName>,
        #[arg(long, default_value_t = 2)]
        keep: usize,
    },
    /// Antigravity lifecycle hook entrypoint (reads JSON on stdin).
    Hook,
}

const fn fetch_policy(no_fetch: bool) -> FetchPolicy {
    if no_fetch {
        FetchPolicy::Skip
    } else {
        FetchPolicy::Fetch
    }
}

fn print_sync(reports: &[RepoSyncReport], root: &Path) {
    if reports.is_empty() {
        println!(
            "No canonical jj repositories found under {}",
            root.display()
        );
        return;
    }
    for r in reports {
        let fetch = match r.fetch {
            FetchOutcome::Fetched => "fetched",
            FetchOutcome::NoRemote => "no-origin",
            FetchOutcome::Skipped => "fetch-skipped",
        };
        let canonical = match r.canonical {
            CanonicalSync::Advanced { base } => format!("advanced to {base}"),
            CanonicalSync::UpToDate => "up-to-date".to_owned(),
            CanonicalSync::NoBase => "no-base".to_owned(),
            CanonicalSync::SkippedDirty => "skipped (dirty)".to_owned(),
            CanonicalSync::SkippedBroken => "skipped (broken)".to_owned(),
        };
        println!(
            "{} ({}): fetch={fetch} canonical={canonical}",
            r.repo,
            r.canonical_path.display()
        );
    }
}

fn print_status(report: &PoolStatusReport, as_json: bool) -> anyhow::Result<()> {
    if as_json {
        let mut out = io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, report)?;
        writeln!(out)?;
        return Ok(());
    }
    if report.repos.is_empty() {
        println!(
            "No canonical jj repositories found under {}",
            report.root.display()
        );
        return Ok(());
    }
    for (repo, info) in &report.repos {
        println!("{repo} ({}):", info.canonical_path.display());
        if info.slots.is_empty() {
            println!("  (no pooled slots yet)");
        }
        for s in &info.slots {
            let owner = s
                .conversation_id
                .as_ref()
                .map_or("unleased", ConversationId::as_str);
            let stale = if s.stale { " [stale]" } else { "" };
            let lease_err = s
                .lease_error
                .as_deref()
                .map_or_else(String::new, |e| format!(" error={e:?}"));
            println!(
                "  slot-{} ({}): state={} owner={owner}{stale} path={}{lease_err}",
                s.slot,
                s.workspace_name,
                s.state,
                s.path.display()
            );
        }
    }
    for err in &report.errors {
        println!("error: {err}");
    }
    Ok(())
}

fn run(command: Command, pool: &WorkspacePool) -> anyhow::Result<ExitCode> {
    match command {
        Command::Hook => {
            // Antigravity hooks must fail open so broken pipes or bad input never wedge sessions.
            let _ = run_hook_io(io::stdin().lock(), io::stdout().lock(), pool);
        }
        Command::Claim {
            repo,
            conv,
            no_fetch,
        } => {
            let (lease, warnings) =
                pool.claim_with_warnings(&repo, &conv, fetch_policy(no_fetch), SystemTime::now())?;
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            println!("{}", lease.path.display());
        }
        Command::Release { repo, conv, force } => {
            let mode = if force {
                ReleaseMode::Force
            } else {
                ReleaseMode::IfClean
            };
            let verb = if pool.release(&repo, &conv, mode)? {
                "released"
            } else {
                "no active"
            };
            println!("{verb} {repo} lease for {conv}");
        }
        Command::Path { repo, conv } => {
            let lease = pool.active_lease_for(&repo, &conv)?;
            println!("{}", lease.path.display());
        }
        Command::Run {
            repo,
            conv,
            command,
        } => {
            let lease = pool.active_lease_for(&repo, &conv)?;
            let Some((program, args)) = command.split_first() else {
                return Ok(ExitCode::SUCCESS);
            };
            let status = ProcessCommand::new(program)
                .args(args)
                .current_dir(&lease.path)
                .status()?;
            return Ok(status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .map_or(ExitCode::FAILURE, ExitCode::from));
        }
        Command::Sync { repo, no_fetch } => {
            let reports = pool.sync(repo.as_ref(), fetch_policy(no_fetch))?;
            print_sync(&reports, pool.config().root());
        }
        Command::Status { json } => print_status(&pool.status(), json)?,
        Command::Prune { repo, keep } => {
            let removed = pool.prune(repo.as_ref(), keep)?;
            if removed.is_empty() {
                println!("nothing to prune");
            }
            for path in removed {
                println!("pruned {}", path.display());
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let Cli {
        root,
        state_dir,
        brain_dir,
        includes_file,
        stale_seconds,
        command,
    } = Cli::parse();
    let mut cfg = PoolConfig::default();
    if let Some(p) = root.filter(|p| !p.as_os_str().is_empty()) {
        cfg = cfg.with_root(p);
    }
    if let Some(p) = state_dir.filter(|p| !p.as_os_str().is_empty()) {
        cfg = cfg.with_state_dir(p);
    }
    if let Some(p) = brain_dir.filter(|p| !p.as_os_str().is_empty()) {
        cfg = cfg.with_brain_dir(p);
    }
    if let Some(p) = includes_file.filter(|p| !p.as_os_str().is_empty()) {
        cfg = cfg.with_includes_file(p);
    }
    if let Some(secs) = stale_seconds.and_then(|s| s.0) {
        cfg = cfg.with_stale_timeout(Duration::from_secs(secs));
    }
    match run(command, &WorkspacePool::new(cfg)) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_seconds_treats_empty_as_unset_and_rejects_invalid() {
        assert_eq!(OptSeconds::from_str("120").unwrap(), OptSeconds(Some(120)));
        assert_eq!(OptSeconds::from_str("").unwrap(), OptSeconds(None));
        assert_eq!(OptSeconds::from_str("  ").unwrap(), OptSeconds(None));
        assert!(OptSeconds::from_str("abc").is_err());

        let parsed = Cli::try_parse_from(["agy-ws", "--stale-seconds", "120", "status"]).unwrap();
        assert_eq!(parsed.stale_seconds, Some(OptSeconds(Some(120))));
        let empty = Cli::try_parse_from(["agy-ws", "--stale-seconds", "", "status"]).unwrap();
        assert_eq!(empty.stale_seconds, Some(OptSeconds(None)));
        assert!(Cli::try_parse_from(["agy-ws", "--stale-seconds", "abc", "status"]).is_err());
    }

    #[test]
    fn empty_path_flags_parse_and_are_ignored() {
        let parsed = Cli::try_parse_from([
            "agy-ws",
            "--root",
            "",
            "--state-dir",
            "",
            "--brain-dir",
            "",
            "status",
        ])
        .unwrap();
        assert_eq!(parsed.root, Some(PathBuf::new()));
        assert_eq!(parsed.state_dir, Some(PathBuf::new()));
        assert_eq!(parsed.brain_dir, Some(PathBuf::new()));
    }

    #[test]
    fn claim_release_and_sync_flags_parse() {
        let claim = Cli::try_parse_from([
            "agy-ws",
            "claim",
            "nix-config",
            "--conv",
            "conv-1",
            "--no-fetch",
        ])
        .unwrap();
        assert!(matches!(
            claim.command,
            Command::Claim { ref repo, ref conv, no_fetch: true }
                if repo.as_str() == "nix-config" && conv.as_str() == "conv-1"
        ));

        let claim_fetch =
            Cli::try_parse_from(["agy-ws", "claim", "nix-config", "--conv", "conv-1"]).unwrap();
        assert!(matches!(
            claim_fetch.command,
            Command::Claim {
                no_fetch: false,
                ..
            }
        ));

        let release =
            Cli::try_parse_from(["agy-ws", "release", "nix-config", "--conv", "conv-1"]).unwrap();
        assert!(matches!(
            release.command,
            Command::Release { ref repo, ref conv, force: false }
                if repo.as_str() == "nix-config" && conv.as_str() == "conv-1"
        ));

        let sync_all = Cli::try_parse_from(["agy-ws", "sync"]).unwrap();
        assert!(matches!(
            sync_all.command,
            Command::Sync {
                repo: None,
                no_fetch: false
            }
        ));

        let sync_one =
            Cli::try_parse_from(["agy-ws", "sync", "--repo", "nix-config", "--no-fetch"]).unwrap();
        assert!(matches!(
            sync_one.command,
            Command::Sync { repo: Some(ref r), no_fetch: true } if r.as_str() == "nix-config"
        ));

        let path_cmd =
            Cli::try_parse_from(["agy-ws", "path", "nix-config", "--conv", "conv-1"]).unwrap();
        assert!(matches!(
            path_cmd.command,
            Command::Path { ref repo, ref conv }
                if repo.as_str() == "nix-config" && conv.as_str() == "conv-1"
        ));

        let run_cmd = Cli::try_parse_from([
            "agy-ws",
            "run",
            "nix-config",
            "--conv",
            "conv-1",
            "--",
            "jj",
            "--no-pager",
            "st",
        ])
        .unwrap();
        assert!(matches!(
            run_cmd.command,
            Command::Run { ref repo, ref conv, ref command }
                if repo.as_str() == "nix-config"
                    && conv.as_str() == "conv-1"
                    && command == &["jj", "--no-pager", "st"]
        ));
    }
}
