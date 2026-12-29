//! Entrypoint for the persistent `deploy-server` daemon.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use deploy_protocol::keys::load_secret_key;
use deploy_server::control_socket::start_control_socket;
use deploy_server::format::{
    DEFAULT_API_BASE, DEFAULT_GITHUB_APP_DIR, DEFAULT_PEER_WAIT_TIMEOUT_SECONDS,
    DEFAULT_QUEUED_TIMEOUT_SECONDS, DEFAULT_REPO, TIMEOUT_CHECK_INTERVAL_SECONDS, now_epoch_secs,
};
use deploy_server::github::{GitHubClient, TokenProvider};
use deploy_server::github_sync::{GitHubSync, GitHubSyncConfig};
use deploy_server::iroh_hub::{bind_server_endpoint, run_iroh_hub};
use deploy_server::log_server::start_log_server;
use deploy_server::notify::NotifyConfig;
use deploy_server::orchestrator::Orchestrator;
use deploy_server::store::Store;
use iroh::EndpointId;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(name = "deploy-server", about = "Iroh NixOS deployment hub daemon")]
struct Args {
    #[arg(long)]
    secret_key_file: PathBuf,
    #[arg(long = "peer", value_name = "HOST=ENDPOINT_ID")]
    peers: Vec<String>,
    #[arg(long = "fleet-shared-peer", value_name = "HOST")]
    fleet_shared_peers: Vec<String>,
    #[arg(long)]
    self_host: Option<String>,
    #[arg(long, default_value = "/var/lib/hydra-deploy/state.db")]
    db_path: PathBuf,
    #[arg(long, default_value = "/run/hydra-deploy/control.sock")]
    control_socket: PathBuf,
    #[arg(long, default_value = "http://127.0.0.1:5000")]
    harmonia_url: String,
    #[arg(long)]
    log_server_listen: Option<String>,
    #[arg(long)]
    deploy_logs_url: Option<String>,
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
    #[arg(long)]
    hydra_api: String,
    #[arg(long)]
    hydra_url: String,
    #[arg(long)]
    allowed_signers: Option<PathBuf>,
    #[arg(long)]
    no_verify_signature: bool,
    #[arg(long, default_value_t = DEFAULT_QUEUED_TIMEOUT_SECONDS)]
    queued_timeout: u64,
    #[arg(long, default_value_t = DEFAULT_PEER_WAIT_TIMEOUT_SECONDS)]
    peer_wait_timeout: u64,
    #[arg(long)]
    disable_mdns: bool,
}

fn parse_peers(specs: &[String]) -> anyhow::Result<BTreeMap<EndpointId, String>> {
    let mut map = BTreeMap::new();
    let mut hosts = std::collections::HashSet::new();
    for spec in specs {
        let (host, raw_id) = spec
            .split_once('=')
            .with_context(|| format!("invalid --peer {spec:?}; expected HOST=ENDPOINT_ID"))?;
        if !deploy_protocol::is_safe_host(host) {
            anyhow::bail!("invalid peer host name {host:?}");
        }
        let id: EndpointId = raw_id
            .parse()
            .with_context(|| format!("invalid EndpointId for peer {host:?}: {raw_id:?}"))?;
        if !hosts.insert(host.to_owned()) {
            anyhow::bail!("duplicate peer host name {host:?}");
        }
        if map.insert(id, host.to_owned()).is_some() {
            anyhow::bail!("duplicate EndpointId {id} in --peer flags");
        }
    }
    Ok(map)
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

fn build_orchestrator(
    args: &Args,
    store: Store,
    allowlisted_hosts: Vec<String>,
    fleet_shared_peers: Vec<String>,
) -> anyhow::Result<Orchestrator<GitHubClient<TokenProvider>>> {
    let token_provider = TokenProvider {
        github_app_dir: args.github_app_dir.clone(),
        app_id: args.app_id.clone(),
        installation_id: args.installation_id.clone(),
        private_key: args.private_key.clone(),
    };
    let gh = GitHubClient::new(token_provider, &args.api_base).context("build GitHub client")?;
    let gh_sync = GitHubSync::new(
        gh,
        store.clone(),
        GitHubSyncConfig {
            repo: args.repo.clone(),
            deploy_logs_url: args.deploy_logs_url.clone(),
            queued_timeout_secs: args.queued_timeout,
        },
    );
    Ok(Orchestrator::new(
        store,
        gh_sync,
        args.self_host.clone(),
        Duration::from_secs(args.peer_wait_timeout),
        args.queued_timeout,
        allowlisted_hosts,
    )
    .with_fleet_shared_peers(fleet_shared_peers))
}

async fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    if !args.no_verify_signature && args.allowed_signers.is_none() {
        anyhow::bail!("--allowed-signers is required unless --no-verify-signature is set");
    }
    if let Some(self_host) = args.self_host.as_deref()
        && !deploy_protocol::is_safe_host(self_host)
    {
        anyhow::bail!("invalid --self-host {self_host:?}");
    }
    if !deploy_server::notify::is_valid_repo(&args.repo) {
        anyhow::bail!("invalid --repo {:?}", args.repo);
    }
    let peers_map = parse_peers(&args.peers)?;
    let mut allowlisted_hosts: Vec<String> = peers_map.values().cloned().collect();
    allowlisted_hosts.sort();
    for peer in &args.fleet_shared_peers {
        if !deploy_protocol::is_safe_host(peer) {
            anyhow::bail!("invalid --fleet-shared-peer {peer:?}");
        }
    }
    let mut fleet_shared_peers = args.fleet_shared_peers.clone();
    fleet_shared_peers.sort();
    fleet_shared_peers.dedup();

    let secret_key =
        load_secret_key(&args.secret_key_file).context("load server Iroh secret key")?;
    let endpoint = bind_server_endpoint(secret_key)
        .await
        .context("bind server Iroh endpoint")?;

    let store = Store::open(&args.db_path).context("open SQLite state database")?;
    let orch = build_orchestrator(&args, store, allowlisted_hosts, fleet_shared_peers)?;
    let resumed_count = orch
        .resume_waiting_self_host()
        .await
        .context("resume waiting self-host deployments")?;
    if resumed_count > 0 {
        tracing::info!(
            count = resumed_count,
            "resumed waiting_for_peers self-host deployments"
        );
    }

    let shutdown = CancellationToken::new();
    let sig_task = tokio::spawn(wait_for_shutdown(shutdown.clone()));

    let log_server = if let Some(listen) = args.log_server_listen.as_deref() {
        let handle = start_log_server(listen, orch.clone(), shutdown.clone())
            .await
            .context("start deploy log HTTP server")?;
        tracing::info!(addr = %handle.addr, "deploy log HTTP server listening");
        Some(handle.task)
    } else {
        None
    };

    let notify_cfg = Arc::new(NotifyConfig {
        hydra_api: args.hydra_api,
        hydra_url: args.hydra_url,
        repo: args.repo,
        verify_signature: !args.no_verify_signature,
        allowed_signers: args.allowed_signers,
        clone_url: None,
    });
    let control_task = start_control_socket(
        &args.control_socket,
        orch.clone(),
        notify_cfg,
        shutdown.clone(),
    )
    .context("start Unix control socket")?;

    let sweep_orch = orch.clone();
    let sweep_stop = shutdown.clone();
    let sweep_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(TIMEOUT_CHECK_INTERVAL_SECONDS));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = sweep_stop.cancelled() => break,
                _ = ticker.tick() => sweep_orch.sweep_timeouts(now_epoch_secs()).await,
            }
        }
    });

    let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]);
    let orch_shutdown = orch.clone();
    run_iroh_hub(
        endpoint,
        Arc::new(peers_map),
        args.harmonia_url,
        args.disable_mdns,
        orch,
        shutdown,
    )
    .await;

    sig_task.abort();
    let _ = sweep_task.await;
    let _ = control_task.await;
    if let Some(task) = log_server {
        let _ = task.await;
    }
    orch_shutdown.shutdown(Duration::from_secs(5)).await;
    Ok(())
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
            tracing::error!(error = %format!("{err:#}"), "deploy-server exited with error");
            ExitCode::FAILURE
        }
    }
}
