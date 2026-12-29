//! CLI entrypoint for `deploy-agent`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use deploy_agent::daemon::{
    DaemonConfig, MdnsMode, SystemdSwitchLauncher, run_agent_with_endpoint,
};
use deploy_agent::switch::{
    HostRole, RollbackMode, SleepInhibit, SwitchConfig, SwitchKind, SwitchPolicy, SystemSwitchOps,
    execute_switch,
};
use deploy_protocol::keys::load_secret_key;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointId};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "deploy-agent",
    about = "Pull-based NixOS deployment agent over Iroh with Harmonia proxy and auto-rollback"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Args)]
struct CommonSwitchArgs {
    #[arg(long, default_value = "/var/lib/deploy-agent")]
    state_dir: PathBuf,
    #[arg(long, default_value = "/run/deploy-agent/worker.sock")]
    worker_socket: PathBuf,
    #[arg(long)]
    self_host: bool,
    #[arg(long = "no-rollback")]
    no_rollback: bool,
    #[arg(long, default_value_t = 45)]
    confirm_timeout: u64,
    #[arg(long = "critical-unit")]
    critical_units: Vec<String>,
    #[arg(long)]
    inhibit_sleep: bool,
}

impl CommonSwitchArgs {
    fn into_parts(self) -> (PathBuf, PathBuf, SwitchPolicy) {
        let policy = SwitchPolicy {
            role: if self.self_host {
                HostRole::SelfHost
            } else {
                HostRole::Agent
            },
            rollback: if self.no_rollback {
                RollbackMode::Disabled
            } else {
                RollbackMode::Enabled
            },
            confirm_timeout_secs: self.confirm_timeout,
            critical_units: self.critical_units,
            inhibit_sleep: if self.inhibit_sleep {
                SleepInhibit::Enabled
            } else {
                SleepInhibit::Disabled
            },
        };
        (self.state_dir, self.worker_socket, policy)
    }
}

#[derive(Debug, Args)]
struct DaemonArgs {
    #[arg(long)]
    host: String,
    #[arg(long)]
    secret_key_file: PathBuf,
    #[arg(long)]
    server_endpoint_id: EndpointId,
    #[command(flatten)]
    common: CommonSwitchArgs,
    #[arg(long = "server-addr-hint")]
    server_addr_hints: Vec<SocketAddr>,
    #[arg(long)]
    disable_mdns: bool,
}

#[derive(Debug, Args)]
struct SwitchArgs {
    #[arg(long)]
    deployment_id: u64,
    #[arg(long)]
    store_path: String,
    #[command(flatten)]
    common: CommonSwitchArgs,
    #[arg(long)]
    cache_proxy_url: Option<String>,
    #[arg(long, default_value_t = 50)]
    cache_priority: u16,
    #[arg(long)]
    rollback_only: bool,
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the persistent deployment agent daemon.
    Daemon(DaemonArgs),
    /// Internal worker executed inside transient `deploy-switch.service`.
    Switch(SwitchArgs),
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
        let mut sigterm = signal(SignalKind::terminate()).expect("register SIGTERM handler");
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

async fn run() -> anyhow::Result<ExitCode> {
    match Cli::parse().command {
        Commands::Daemon(args) => {
            let secret_key =
                load_secret_key(&args.secret_key_file).context("load agent Iroh secret key")?;
            let endpoint = Endpoint::builder(presets::N0)
                .secret_key(secret_key)
                .bind()
                .await
                .context("bind Iroh endpoint")?;
            let (state_dir, worker_socket, policy) = args.common.into_parts();
            let cfg = DaemonConfig {
                host: args.host,
                server_endpoint_id: args.server_endpoint_id,
                state_dir,
                worker_socket,
                policy,
                server_addr_hints: args.server_addr_hints,
                mdns: if args.disable_mdns {
                    MdnsMode::Disabled
                } else {
                    MdnsMode::Enabled
                },
            };
            let shutdown = CancellationToken::new();
            let sig_task = tokio::spawn(wait_for_shutdown(shutdown.clone()));
            let res =
                run_agent_with_endpoint(&cfg, endpoint, SystemdSwitchLauncher, shutdown).await;
            sig_task.abort();
            res?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Switch(args) => {
            if !args.rollback_only && !deploy_protocol::is_safe_store_path(&args.store_path) {
                anyhow::bail!("refusing unsafe --store-path {:?}", args.store_path);
            }
            let (state_dir, worker_socket, policy) = args.common.into_parts();
            let cfg = SwitchConfig {
                deployment_id: args.deployment_id,
                store_path: args.store_path,
                worker_socket: worker_socket.clone(),
                state_dir: state_dir.clone(),
                cache_proxy_url: args.cache_proxy_url,
                cache_priority: args.cache_priority,
                policy,
                kind: if args.rollback_only {
                    SwitchKind::RollbackOnly
                } else {
                    SwitchKind::Deploy
                },
                force: args.force,
            };
            let is_rollback_only = cfg.kind == SwitchKind::RollbackOnly;
            let (ops, mut log_task) =
                SystemSwitchOps::start(worker_socket, state_dir, args.deployment_id);
            let final_phase = execute_switch(&cfg, &ops).await;
            drop(ops);
            if tokio::time::timeout(std::time::Duration::from_secs(5), &mut log_task)
                .await
                .is_err()
            {
                tracing::warn!("timed out waiting for log sender task; aborting");
                log_task.abort();
            }
            if final_phase == deploy_protocol::DeployPhase::Succeeded
                || (is_rollback_only && final_phase == deploy_protocol::DeployPhase::RolledBack)
            {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::FAILURE)
            }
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
        Ok(code) => code,
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "deploy-agent exited with error");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use deploy_agent::daemon::switch_subcommand_args;
    use deploy_protocol::keys::generate_keypair;

    use super::*;

    fn test_daemon_cfg(rollback: RollbackMode) -> DaemonConfig {
        let (_, server_endpoint_id) = generate_keypair();
        DaemonConfig {
            host: "nephele".to_owned(),
            server_endpoint_id,
            state_dir: PathBuf::from("/var/lib/deploy-agent"),
            worker_socket: PathBuf::from("/run/deploy-agent/worker.sock"),
            policy: SwitchPolicy {
                role: HostRole::SelfHost,
                rollback,
                confirm_timeout_secs: 60,
                critical_units: vec!["nginx.service".to_owned()],
                inhibit_sleep: SleepInhibit::Enabled,
            },
            server_addr_hints: Vec::new(),
            mdns: MdnsMode::Disabled,
        }
    }

    #[test]
    fn daemon_cli_parses_default_and_no_rollback() {
        let (_, id) = generate_keypair();
        let id_str = id.to_string();
        let default_cli = Cli::try_parse_from([
            "deploy-agent",
            "daemon",
            "--host",
            "nephele",
            "--secret-key-file",
            "/tmp/key",
            "--server-endpoint-id",
            &id_str,
        ])
        .expect("parse default daemon args");
        let Commands::Daemon(args) = default_cli.command else {
            panic!("expected daemon subcommand");
        };
        assert_eq!(args.common.into_parts().2.rollback, RollbackMode::Enabled);

        let no_rb_cli = Cli::try_parse_from([
            "deploy-agent",
            "daemon",
            "--host",
            "nephele",
            "--secret-key-file",
            "/tmp/key",
            "--server-endpoint-id",
            &id_str,
            "--no-rollback",
        ])
        .expect("parse --no-rollback daemon args");
        let Commands::Daemon(args) = no_rb_cli.command else {
            panic!("expected daemon subcommand");
        };
        assert_eq!(args.common.into_parts().2.rollback, RollbackMode::Disabled);
    }

    #[test]
    fn switch_subcommand_args_round_trip_through_clap() {
        let enabled_cfg = test_daemon_cfg(RollbackMode::Enabled);
        let mut argv = vec![OsString::from("deploy-agent")];
        argv.extend(switch_subcommand_args(
            &enabled_cfg,
            42,
            "/nix/store/next",
            false,
            true,
        ));
        let parsed = Cli::try_parse_from(argv).expect("parse switch args with rollback enabled");
        let Commands::Switch(switch_args) = parsed.command else {
            panic!("expected switch subcommand");
        };
        let (_, _, policy) = switch_args.common.into_parts();
        assert_eq!(policy, enabled_cfg.policy);
        assert!(!switch_args.rollback_only);
        assert!(switch_args.force);

        let disabled_cfg = test_daemon_cfg(RollbackMode::Disabled);
        let mut argv = vec![OsString::from("deploy-agent")];
        argv.extend(switch_subcommand_args(&disabled_cfg, 43, "", true, true));
        let parsed = Cli::try_parse_from(argv).expect("parse switch args with rollback disabled");
        let Commands::Switch(switch_args) = parsed.command else {
            panic!("expected switch subcommand");
        };
        let (_, _, policy) = switch_args.common.into_parts();
        assert_eq!(policy, disabled_cfg.policy);
        assert!(switch_args.rollback_only);
        assert!(!switch_args.force);
    }
}
