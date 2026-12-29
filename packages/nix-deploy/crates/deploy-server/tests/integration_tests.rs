use std::collections::{BTreeMap, HashMap};
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use deploy_agent::cache_proxy::start_cache_proxy;
use deploy_agent::daemon::{DaemonConfig, MdnsMode, SwitchLauncher, run_agent_with_endpoint};
use deploy_agent::switch::{HostRole, RollbackMode, SleepInhibit, SwitchPolicy};
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::keys::generate_keypair;
use deploy_protocol::{
    ControlEvent, ControlRequest, DEPLOY_ALPN, DeployCommand, DeployPhase, PathKind, PhaseReport,
};
use deploy_server::control_socket::start_control_socket;
use deploy_server::format::{
    HostBuild, MAX_CHECK_OUTPUT_TEXT_CHARS, ReadBodyError, build_runlog_url, diff_hash,
    extract_flake_rev, extract_flake_rev_for_repo, extract_host_builds, format_check_output,
    format_queued_check_output, read_bounded_http_body, safe_http_url,
};
use deploy_server::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, GitHubClient, GitHubError,
    TokenSource, UpdateCheckRun,
};
use deploy_server::github_sync::{
    GitHubSync, GitHubSyncConfig, create_queued_on_github, supersede_queued, sync_deployment_phase,
    timeout_deployment,
};
use deploy_server::iroh_hub::run_iroh_hub;
use deploy_server::log_server::{render_deploy_log_html, start_log_server, try_render_index_html};
use deploy_server::notify::{
    CommitVerifier, HydraFetcher, MAX_HYDRA_JSON_BYTES, NotifyConfig, NotifyError, NotifyInput,
    is_valid_repo, read_bounded_hydra_json_file, run_notify, verify_commit_signature,
};
use deploy_server::orchestrator::{BatchContext, Orchestrator};
use deploy_server::store::{
    DeploymentKind, DeploymentRecord, LogAppendOutcome, MAX_LOG_BYTES_PER_DEPLOYMENT,
    NewDeployment, PhaseUpdate, PhaseUpdateOutcome, Store, TimeoutState,
};
use iroh::Endpoint;
use iroh::endpoint::presets;
use serde_json::{Value, json};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct FakeGhState {
    next_id: u64,
    latest_status: HashMap<u64, (String, String)>,
    fail_422_once: Vec<u64>,
    fail_check_update_once: Vec<u64>,
    fail_status_once: Vec<u64>,
    check_runs: Vec<(u64, String, Option<String>)>,
    check_run_summaries: Vec<(u64, String, Option<String>)>,
    deployments_created: Vec<String>,
}

#[derive(Clone, Default)]
struct FakeGitHub {
    state: Arc<Mutex<FakeGhState>>,
}

impl GitHubApi for FakeGitHub {
    fn create_deployment(
        &self,
        _repo: &str,
        req: CreateDeployment<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> + Send {
        let id = {
            let mut st = self.state.lock().expect("lock");
            st.next_id += 1;
            let id = st.next_id;
            st.deployments_created.push(req.environment.to_owned());
            id
        };
        ready(Ok(id))
    }

    fn get_latest_deployment_status(
        &self,
        _repo: &str,
        deployment_id: u64,
    ) -> impl Future<Output = Result<(Option<String>, Option<String>), GitHubError>> + Send {
        let pair = self
            .state
            .lock()
            .expect("lock")
            .latest_status
            .get(&deployment_id)
            .cloned()
            .map_or((None, None), |(s, d)| (Some(s), Some(d)));
        ready(Ok(pair))
    }

    fn create_deployment_status(
        &self,
        _repo: &str,
        deployment_id: u64,
        req: CreateDeploymentStatus<'_>,
    ) -> impl Future<Output = Result<Value, GitHubError>> + Send {
        let res = {
            let mut st = self.state.lock().expect("lock");
            if let Some(pos) = st
                .fail_status_once
                .iter()
                .position(|&id| id == deployment_id)
            {
                st.fail_status_once.remove(pos);
                Err(GitHubError::Api {
                    status: 503,
                    message: "unavailable".to_owned(),
                })
            } else if let Some(pos) = st.fail_422_once.iter().position(|&id| id == deployment_id) {
                st.fail_422_once.remove(pos);
                st.latest_status.insert(
                    deployment_id,
                    ("inactive".to_owned(), "inactive".to_owned()),
                );
                Err(GitHubError::Api {
                    status: 422,
                    message: "inactive".to_owned(),
                })
            } else {
                st.latest_status.insert(
                    deployment_id,
                    (req.state.to_owned(), req.description.to_owned()),
                );
                drop(st);
                Ok(json!({ "state": req.state }))
            }
        };
        ready(res)
    }

    fn create_check_run(
        &self,
        _repo: &str,
        req: CreateCheckRun<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> + Send {
        let id = {
            let mut st = self.state.lock().expect("lock");
            st.next_id += 1;
            let id = st.next_id;
            let summary = req.output.as_ref().map(|o| o.summary.clone());
            let text = req.output.and_then(|o| o.text);
            st.check_runs.push((id, req.status.to_owned(), text));
            st.check_run_summaries
                .push((id, req.status.to_owned(), summary));
            id
        };
        ready(Ok(id))
    }

    fn update_check_run(
        &self,
        _repo: &str,
        check_run_id: u64,
        req: UpdateCheckRun<'_>,
    ) -> impl Future<Output = Result<Value, GitHubError>> + Send {
        let res = {
            let mut st = self.state.lock().expect("lock");
            if let Some(pos) = st
                .fail_check_update_once
                .iter()
                .position(|&id| id == check_run_id)
            {
                st.fail_check_update_once.remove(pos);
                Err(GitHubError::Api {
                    status: 500,
                    message: "transient".to_owned(),
                })
            } else {
                let summary = req.output.as_ref().map(|o| o.summary.clone());
                let text = req.output.and_then(|o| o.text);
                let label = req.conclusion.unwrap_or("updated").to_owned();
                st.check_runs.push((check_run_id, label.clone(), text));
                st.check_run_summaries.push((check_run_id, label, summary));
                drop(st);
                Ok(json!({ "id": check_run_id }))
            }
        };
        ready(res)
    }
}

#[derive(Clone, Default)]
struct FakeLauncher {
    launched: Arc<Mutex<Vec<DeployCommand>>>,
    rollbacks: Arc<Mutex<Vec<u64>>>,
}

impl SwitchLauncher for FakeLauncher {
    fn is_active(&self) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn launch_deploy(
        &self,
        _cfg: &DaemonConfig,
        cmd: &DeployCommand,
        _cache_proxy_url: &str,
        _cache_priority: u16,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        self.launched.lock().expect("lock").push(cmd.clone());
        ready(Ok(()))
    }

    fn launch_rollback(
        &self,
        _cfg: &DaemonConfig,
        deployment_id: u64,
    ) -> impl Future<Output = anyhow::Result<()>> + Send {
        self.rollbacks.lock().expect("lock").push(deployment_id);
        ready(Ok(()))
    }
}

fn install_ring() {
    #[expect(
        deprecated,
        reason = "rustls ring provider installation keeps aws-lc-sys out of the build"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn make_orch_with_peer_wait(
    store: &Store,
    self_host: Option<&str>,
    peer_wait_timeout: Duration,
    hosts: &[&str],
) -> Orchestrator<FakeGitHub> {
    let sync = GitHubSync::new(
        FakeGitHub::default(),
        store.clone(),
        GitHubSyncConfig {
            repo: "owner/repo".to_owned(),
            deploy_logs_url: Some("https://deploy-logs.example.test".to_owned()),
            queued_timeout_secs: 60,
        },
    );
    Orchestrator::new(
        store.clone(),
        sync,
        self_host.map(str::to_owned),
        peer_wait_timeout,
        60,
        hosts.iter().copied().map(str::to_owned).collect(),
    )
}

fn make_orch(store: &Store, self_host: Option<&str>, hosts: &[&str]) -> Orchestrator<FakeGitHub> {
    make_orch_with_peer_wait(store, self_host, Duration::from_secs(5), hosts)
}

async fn bind_minimal_server(secret: iroh_base::SecretKey) -> (Endpoint, Vec<SocketAddr>) {
    let ep = Endpoint::builder(presets::Minimal)
        .secret_key(secret)
        .alpns(vec![DEPLOY_ALPN.to_vec()])
        .bind()
        .await
        .expect("bind minimal server");
    let addrs: Vec<SocketAddr> = ep.addr().ip_addrs().copied().collect();
    (ep, addrs)
}

async fn spawn_fake_harmonia(shutdown: &CancellationToken) -> SocketAddr {
    let app = Router::new()
        .route(
            "/nix-cache-info",
            get(|| async { "StoreDir: /nix/store\n" }),
        )
        .route("/nar/sample.nar.zst", get(|| async { "NAR-BYTES-OK" }))
        .route(
            "/nar/04fni1dnlb4bzqg6sdxcsys9r321yg7k2mjg1ni46qnncalgrfdv.nar",
            get(
                |axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| async move {
                    if query.get("hash").map(String::as_str)
                        == Some("1h187avfwnrs2cgs8m3ymn5m8k9scpl7")
                    {
                        (StatusCode::OK, "HARMONIA-QUERY-NAR-OK")
                    } else {
                        (StatusCode::NOT_FOUND, "missing outhash")
                    }
                },
            ),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop = shutdown.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await;
    });
    addr
}

async fn assert_proxy_serves_and_validates(
    agent_ep: &Endpoint,
    server_addr: iroh::EndpointAddr,
    shutdown: &CancellationToken,
) {
    let conn = agent_ep
        .connect(server_addr, DEPLOY_ALPN)
        .await
        .expect("connect for proxy");
    let (conn_tx, conn_rx) = watch::channel(Some(conn));
    let proxy = start_cache_proxy(conn_rx, shutdown.clone())
        .await
        .expect("start proxy");
    let client = reqwest::Client::new();
    let info = client
        .get(format!("{}/nix-cache-info", proxy.url()))
        .send()
        .await
        .expect("cache-info");
    assert_eq!(info.status(), StatusCode::OK);
    assert_eq!(info.text().await.expect("body"), "StoreDir: /nix/store\n");

    let nar = client
        .get(format!("{}/nar/sample.nar.zst", proxy.url()))
        .send()
        .await
        .expect("nar");
    assert_eq!(nar.status(), StatusCode::OK);
    assert_eq!(nar.text().await.expect("nar body"), "NAR-BYTES-OK");

    let query_nar = client
        .get(format!(
            "{}/nar/04fni1dnlb4bzqg6sdxcsys9r321yg7k2mjg1ni46qnncalgrfdv.nar?hash=1h187avfwnrs2cgs8m3ymn5m8k9scpl7",
            proxy.url()
        ))
        .send()
        .await
        .expect("query nar");
    assert_eq!(query_nar.status(), StatusCode::OK);
    assert_eq!(
        query_nar.text().await.expect("query nar body"),
        "HARMONIA-QUERY-NAR-OK"
    );

    assert_eq!(
        client
            .get(format!("{}/nar/sample.nar.zst?evil=1", proxy.url()))
            .send()
            .await
            .expect("bad nar query")
            .status(),
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        client
            .get(format!("{}/secret", proxy.url()))
            .send()
            .await
            .expect("bad")
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{}/nix-cache-info?evil=1", proxy.url()))
            .send()
            .await
            .expect("query")
            .status(),
        StatusCode::BAD_REQUEST
    );
    drop(conn_tx);
    proxy.task.abort();
}

#[tokio::test]
async fn iroh_end_to_end_auth_dispatch_and_harmonia_proxy() {
    install_ring();
    let tmp = tempfile::tempdir().expect("tempdir");
    let (server_secret, server_id) = generate_keypair();
    let (agent_secret, agent_id) = generate_keypair();
    let (rogue_secret, _) = generate_keypair();
    let shutdown = CancellationToken::new();
    let harmonia_addr = spawn_fake_harmonia(&shutdown).await;
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["nephele"]);

    let (server_ep, server_addrs) = bind_minimal_server(server_secret).await;
    let peers = Arc::new(BTreeMap::from([(agent_id, "nephele".to_owned())]));
    let hub_task = tokio::spawn(run_iroh_hub(
        server_ep,
        peers,
        format!("http://{harmonia_addr}"),
        true,
        orch.clone(),
        shutdown.clone(),
    ));

    let server_addr = server_addrs
        .iter()
        .fold(iroh::EndpointAddr::new(server_id), |a, &ip| {
            a.with_ip_addr(ip)
        });
    let rogue_ep = Endpoint::builder(presets::Minimal)
        .secret_key(rogue_secret)
        .bind()
        .await
        .expect("rogue");
    if let Ok(conn) = rogue_ep.connect(server_addr.clone(), DEPLOY_ALPN).await {
        let _ = conn.closed().await;
    }
    assert!(!orch.sessions.is_online("nephele").await);
    rogue_ep.close().await;

    let agent_ep = Endpoint::builder(presets::Minimal)
        .secret_key(agent_secret)
        .bind()
        .await
        .expect("agent");
    let launcher = FakeLauncher::default();
    let agent_cfg = DaemonConfig {
        host: "nephele".to_owned(),
        server_endpoint_id: server_id,
        state_dir: tmp.path().join("agent"),
        worker_socket: tmp.path().join("worker.sock"),
        policy: SwitchPolicy {
            role: HostRole::Agent,
            rollback: RollbackMode::Enabled,
            confirm_timeout_secs: 10,
            critical_units: Vec::new(),
            inhibit_sleep: SleepInhibit::Disabled,
        },
        server_addr_hints: server_addrs,
        mdns: MdnsMode::Disabled,
    };
    let agent_ep_c = agent_ep.clone();
    let launcher_c = launcher.clone();
    let stop_c = shutdown.clone();
    let agent_task = tokio::spawn(async move {
        run_agent_with_endpoint(&agent_cfg, agent_ep_c, launcher_c, stop_c).await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !orch.sessions.is_online("nephele").await {
        assert!(tokio::time::Instant::now() < deadline, "agent offline");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let ctx = BatchContext {
        rev: "a".repeat(40),
        req_build_id: 1,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/1".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    let builds = [HostBuild {
        host: "nephele".to_owned(),
        build_id: 2,
        store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nephele".to_owned(),
    }];
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("dispatch");

    let wait_launch = tokio::time::Instant::now() + Duration::from_secs(5);
    while launcher.launched.lock().expect("lock").is_empty() {
        assert!(tokio::time::Instant::now() < wait_launch, "no deploy cmd");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_proxy_serves_and_validates(&agent_ep, server_addr, &shutdown).await;
    shutdown.cancel();
    let _ = agent_task.await;
    let _ = hub_task.await;
}

#[tokio::test]
async fn sqlite_retention_and_log_idempotency() {
    let store = Store::open_in_memory().expect("store");
    for i in 0..60 {
        let dep = store
            .create_deployment(&NewDeployment {
                host: "azalea".to_owned(),
                rev: None,
                store_path: format!("/nix/store/{i:032}-sys"),
                build_id: Some(i),
                req_build_id: None,
                runlog_uuid: None,
                log_url: None,
                environment_url: None,
                now: 100 + i64::try_from(i).expect("fit"),
                force: false,
                initial_phase: DeployPhase::Queued,
                is_rollback: false,
            })
            .expect("insert");
        assert!(matches!(
            store
                .append_log_chunk(dep.id, "azalea", 0, "line1\n")
                .expect("c0"),
            LogAppendOutcome::Inserted { seq: 0, .. }
        ));
        assert_eq!(
            store
                .append_log_chunk(dep.id, "azalea", 0, "dup\n")
                .expect("dup"),
            LogAppendOutcome::Ignored
        );
        assert!(matches!(
            store
                .append_log_chunk(dep.id, "azalea", 1, "line2\n")
                .expect("c1"),
            LogAppendOutcome::Inserted { seq: 1, .. }
        ));
        assert_eq!(store.get_log_text(dep.id).expect("log"), "line1\nline2\n");
    }
    assert_eq!(store.recent_deployments(100).expect("recent").len(), 50);
}

#[tokio::test]
async fn phased_rollout_holds_self_behind_online_peer() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["carbon", "nephele", "dahlia"]);
    let (self_tx, mut self_rx) = tokio::sync::mpsc::channel(8);
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("carbon", self_tx, PathKind::Direct)
        .await;
    let _ = orch
        .sessions
        .register("nephele", peer_tx, PathKind::Direct)
        .await;

    let builds = extract_host_builds(
        &json!([
            { "id": 1, "buildstatus": 0, "job": "nixosConfigurations.carbon", "buildoutputs": { "out": { "path": "/nix/store/cccccccc-carbon" } } },
            { "id": 2, "buildstatus": 0, "job": "nixosConfigurations.nephele", "buildoutputs": { "out": { "path": "/nix/store/nnnnnnnn-nephele" } } },
            { "id": 3, "buildstatus": 0, "job": "nixosConfigurations.dahlia", "buildoutputs": { "out": { "path": "/nix/store/dddddddd-dahlia" } } }
        ]),
        Some("carbon"),
    );
    assert_eq!(builds.last().map(|b| b.host.as_str()), Some("carbon"));
    let ctx = BatchContext {
        rev: "b".repeat(40),
        req_build_id: 99,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/99".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("batch");
    let peer_cmd = tokio::time::timeout(Duration::from_secs(1), peer_rx.recv())
        .await
        .expect("peer cmd")
        .expect("some");
    let deploy_protocol::ServerMessage::Deploy(cmd) = peer_cmd else {
        panic!("expected deploy cmd, got {peer_cmd:?}");
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(250), self_rx.recv())
            .await
            .is_err()
    );
    orch.handle_phase_update(
        "nephele",
        &PhaseReport {
            deployment_id: cmd.deployment_id,
            store_path: cmd.store_path.clone(),
            previous_path: None,
            phase: DeployPhase::Succeeded,
            started_at: 10,
            finished_at: Some(20),
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("phase update");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), self_rx.recv())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn phased_rollout_waits_for_in_progress_peer_across_disconnect() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["carbon", "nephele", "dahlia"]);
    let (self_tx, mut self_rx) = tokio::sync::mpsc::channel(8);
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("carbon", self_tx, PathKind::Direct)
        .await;
    let (peer_conn_id, _peer_cancel) = orch
        .sessions
        .register("nephele", peer_tx, PathKind::Direct)
        .await;

    let builds = extract_host_builds(
        &json!([
            { "id": 1, "buildstatus": 0, "job": "nixosConfigurations.carbon", "buildoutputs": { "out": { "path": "/nix/store/cccccccc-carbon" } } },
            { "id": 2, "buildstatus": 0, "job": "nixosConfigurations.nephele", "buildoutputs": { "out": { "path": "/nix/store/nnnnnnnn-nephele" } } },
            { "id": 3, "buildstatus": 0, "job": "nixosConfigurations.dahlia", "buildoutputs": { "out": { "path": "/nix/store/dddddddd-dahlia" } } }
        ]),
        Some("carbon"),
    );
    let ctx = BatchContext {
        rev: "b".repeat(40),
        req_build_id: 99,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/99".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("batch");
    let peer_cmd = tokio::time::timeout(Duration::from_secs(1), peer_rx.recv())
        .await
        .expect("peer cmd")
        .expect("some");
    let deploy_protocol::ServerMessage::Deploy(cmd) = peer_cmd else {
        panic!("expected deploy cmd, got {peer_cmd:?}");
    };

    orch.handle_phase_update(
        "nephele",
        &PhaseReport {
            deployment_id: cmd.deployment_id,
            store_path: cmd.store_path.clone(),
            previous_path: None,
            phase: DeployPhase::Switching,
            started_at: 10,
            finished_at: None,
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("switching update");
    orch.sessions.unregister("nephele", peer_conn_id).await;

    assert!(
        tokio::time::timeout(Duration::from_millis(300), self_rx.recv())
            .await
            .is_err()
    );

    let (peer_tx2, _peer_rx2) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("nephele", peer_tx2, PathKind::Direct)
        .await;
    orch.handle_phase_update(
        "nephele",
        &PhaseReport {
            deployment_id: cmd.deployment_id,
            store_path: cmd.store_path,
            previous_path: None,
            phase: DeployPhase::Succeeded,
            started_at: 10,
            finished_at: Some(20),
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("succeeded update");

    let self_cmd = tokio::time::timeout(Duration::from_secs(2), self_rx.recv())
        .await
        .expect("self cmd")
        .expect("some");
    assert!(matches!(
        self_cmd,
        deploy_protocol::ServerMessage::Deploy(_)
    ));
}

#[tokio::test]
async fn phased_rollout_releases_self_if_queued_peer_disconnects() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["carbon", "nephele"]);
    let (self_tx, mut self_rx) = tokio::sync::mpsc::channel(8);
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("carbon", self_tx, PathKind::Direct)
        .await;
    let (peer_conn_id, _peer_cancel) = orch
        .sessions
        .register("nephele", peer_tx, PathKind::Direct)
        .await;

    let builds = extract_host_builds(
        &json!([
            { "id": 1, "buildstatus": 0, "job": "nixosConfigurations.carbon", "buildoutputs": { "out": { "path": "/nix/store/cccccccc-carbon" } } },
            { "id": 2, "buildstatus": 0, "job": "nixosConfigurations.nephele", "buildoutputs": { "out": { "path": "/nix/store/nnnnnnnn-nephele" } } }
        ]),
        Some("carbon"),
    );
    let ctx = BatchContext {
        rev: "b".repeat(40),
        req_build_id: 99,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/99".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("batch");
    let peer_cmd = tokio::time::timeout(Duration::from_secs(1), peer_rx.recv())
        .await
        .expect("peer cmd")
        .expect("some");
    assert!(matches!(
        peer_cmd,
        deploy_protocol::ServerMessage::Deploy(_)
    ));

    assert!(
        tokio::time::timeout(Duration::from_millis(200), self_rx.recv())
            .await
            .is_err()
    );

    orch.sessions.unregister("nephele", peer_conn_id).await;
    let self_cmd = tokio::time::timeout(Duration::from_secs(2), self_rx.recv())
        .await
        .expect("self cmd")
        .expect("some");
    assert!(matches!(
        self_cmd,
        deploy_protocol::ServerMessage::Deploy(_)
    ));
}

#[tokio::test]
async fn phased_rollout_times_out_disconnected_in_progress_peer() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch_with_peer_wait(
        &store,
        Some("carbon"),
        Duration::from_millis(400),
        &["carbon", "nephele"],
    );
    let (self_tx, mut self_rx) = tokio::sync::mpsc::channel(8);
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("carbon", self_tx, PathKind::Direct)
        .await;
    let (peer_conn_id, _peer_cancel) = orch
        .sessions
        .register("nephele", peer_tx, PathKind::Direct)
        .await;

    let builds = extract_host_builds(
        &json!([
            { "id": 1, "buildstatus": 0, "job": "nixosConfigurations.carbon", "buildoutputs": { "out": { "path": "/nix/store/cccccccc-carbon" } } },
            { "id": 2, "buildstatus": 0, "job": "nixosConfigurations.nephele", "buildoutputs": { "out": { "path": "/nix/store/nnnnnnnn-nephele" } } }
        ]),
        Some("carbon"),
    );
    let ctx = BatchContext {
        rev: "b".repeat(40),
        req_build_id: 99,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/99".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("batch");
    let peer_cmd = tokio::time::timeout(Duration::from_secs(1), peer_rx.recv())
        .await
        .expect("peer cmd")
        .expect("some");
    let deploy_protocol::ServerMessage::Deploy(cmd) = peer_cmd else {
        panic!("expected deploy cmd, got {peer_cmd:?}");
    };

    orch.handle_phase_update(
        "nephele",
        &PhaseReport {
            deployment_id: cmd.deployment_id,
            store_path: cmd.store_path,
            previous_path: None,
            phase: DeployPhase::Switching,
            started_at: 10,
            finished_at: None,
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("switching update");
    orch.sessions.unregister("nephele", peer_conn_id).await;

    assert!(
        tokio::time::timeout(Duration::from_millis(150), self_rx.recv())
            .await
            .is_err()
    );
    let self_cmd = tokio::time::timeout(Duration::from_secs(3), self_rx.recv())
        .await
        .expect("self cmd after peer_wait_timeout")
        .expect("some");
    assert!(matches!(
        self_cmd,
        deploy_protocol::ServerMessage::Deploy(_)
    ));
}

#[tokio::test]
async fn github_sync_422_replacement_timeout_and_no_raw_logs() {
    let store = Store::open_in_memory().expect("store");
    let gh = FakeGitHub::default();
    let cfg = GitHubSyncConfig {
        repo: "owner/repo".to_owned(),
        deploy_logs_url: Some("https://deploy-logs.example.test".to_owned()),
        queued_timeout_secs: 900,
    };
    let dep = store
        .create_deployment(&NewDeployment {
            host: "azalea".to_owned(),
            rev: Some("c".repeat(40)),
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-azalea".to_owned(),
            build_id: Some(12),
            req_build_id: Some(10),
            runlog_uuid: None,
            log_url: Some("https://hydra.example.test/build/10".to_owned()),
            environment_url: Some("https://hydra.example.test/build/12".to_owned()),
            now: 1000,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep");
    store
        .append_log_chunk(dep.id, "azalea", 0, "SECRET_SWITCH_LOG_LINE\n")
        .expect("log");

    create_queued_on_github(&gh, &store, &cfg.repo, dep.id).await;
    timeout_deployment(&gh, &store, &cfg, dep.id, 2000).await;
    let after_timeout = store.get_deployment(dep.id).expect("get").expect("some");
    assert!(after_timeout.is_timed_out());
    assert!(after_timeout.check_run_completed);

    let orig_gh_id = after_timeout.gh_deployment_id.expect("gh dep id");
    gh.state
        .lock()
        .expect("lock")
        .fail_422_once
        .push(orig_gh_id);
    store
        .update_phase(
            dep.id,
            "azalea",
            &PhaseUpdate {
                phase: DeployPhase::Succeeded,
                previous_path: Some("/nix/store/prev"),
                started_at: Some(2100),
                finished_at: Some(2115),
                diff: Some("foo: 1 -> 2\n"),
                recovery_summary: None,
                quarantined: false,
                now: 2115,
            },
        )
        .expect("update");
    let fps = AsyncMutex::new(BTreeMap::new());
    sync_deployment_phase(&gh, &store, &cfg, &fps, dep.id, 2115).await;
    let final_dep = store.get_deployment(dep.id).expect("get").expect("some");
    assert_ne!(
        final_dep.gh_active_deployment_id,
        final_dep.gh_deployment_id
    );

    let check = format_check_output(
        &final_dep,
        false,
        Some("https://deploy-logs.example.test/azalea/1"),
    );
    let text = check.text.unwrap_or_default();
    assert!(text.contains("foo: 1 -> 2"));
    assert!(!text.contains("SECRET_SWITCH_LOG_LINE"));
}

#[tokio::test]
async fn log_server_html_escaping_refresh_and_control_socket() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["sakura"]);
    let dep = store
        .create_deployment(&NewDeployment {
            host: "sakura".to_owned(),
            rev: Some("d".repeat(40)),
            store_path: "/nix/store/dddddddd-sakura".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep");
    store
        .update_phase(
            dep.id,
            "sakura",
            &PhaseUpdate {
                phase: DeployPhase::Switching,
                previous_path: None,
                started_at: Some(100),
                finished_at: None,
                diff: Some("<script>alert(1)</script>"),
                recovery_summary: None,
                quarantined: false,
                now: 101,
            },
        )
        .expect("phase");
    let cur = store.get_deployment(dep.id).expect("get").expect("some");
    let html = render_deploy_log_html(&cur, "<img src=x onerror=alert(1)>").expect("render html");
    assert!(html.contains("http-equiv=\"refresh\""));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("<img src=x"));
    assert!(
        try_render_index_html(&orch)
            .await
            .expect("render index")
            .contains("sakura")
    );

    let shutdown = CancellationToken::new();
    let server = start_log_server("127.0.0.1:0", orch.clone(), shutdown.clone())
        .await
        .expect("log server");
    let resp = reqwest::get(format!("http://{}/sakura/{}", server.addr, dep.id))
        .await
        .expect("get page");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; style-src 'unsafe-inline'")
    );

    let sock = tmp.path().join("control.sock");
    let notify_cfg = Arc::new(NotifyConfig {
        hydra_api: "http://127.0.0.1:1".to_owned(),
        hydra_url: "https://hydra.example.test".to_owned(),
        repo: "owner/repo".to_owned(),
        verify_signature: false,
        allowed_signers: None,
        clone_url: None,
    });
    let ctrl_task =
        start_control_socket(&sock, orch, notify_cfg, shutdown.clone()).expect("control socket");
    let mut stream = UnixStream::connect(&sock).await.expect("connect sock");
    write_frame(&mut stream, &ControlRequest::Status)
        .await
        .expect("write status");
    let ev: ControlEvent = read_frame(&mut stream).await.expect("read").expect("some");
    assert!(matches!(ev, ControlEvent::StatusSnapshot { hosts } if hosts.len() == 1));
    shutdown.cancel();
    let _ = server.task.await;
    let _ = ctrl_task.await;
}

fn seed_sakura_status_deployments(store: &Store) -> u64 {
    let dep1 = store
        .create_deployment(&NewDeployment {
            host: "sakura".to_owned(),
            rev: Some("1".repeat(40)),
            store_path: "/nix/store/11111111-sakura".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 90,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep1");
    assert!(matches!(
        store
            .append_log_chunk(dep1.id, "sakura", 0, "first log\n")
            .expect("append dep1"),
        LogAppendOutcome::Inserted { .. }
    ));
    let dep2 = store
        .create_deployment(&NewDeployment {
            host: "sakura".to_owned(),
            rev: Some("2".repeat(40)),
            store_path: "/nix/store/22222222-sakura".to_owned(),
            build_id: Some(2),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep2");
    for (phase, finished_at, now) in [
        (DeployPhase::Switching, None, 105),
        (DeployPhase::Succeeded, Some(112), 112),
    ] {
        store
            .update_phase(
                dep2.id,
                "sakura",
                &PhaseUpdate {
                    phase,
                    previous_path: Some("/nix/store/11111111-sakura"),
                    started_at: Some(100),
                    finished_at,
                    diff: Some("pkg: 1 -> 2\n"),
                    recovery_summary: None,
                    quarantined: false,
                    now,
                },
            )
            .expect("update phase");
    }
    assert!(matches!(
        store
            .append_log_chunk(dep2.id, "sakura", 0, "second log\n")
            .expect("append dep2"),
        LogAppendOutcome::Inserted { .. }
    ));
    dep2.id
}

fn header_value<'a>(resp: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn log_server_status_json_and_method_restriction() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["sakura"]);
    let dep2_id = seed_sakura_status_deployments(&store);
    let shutdown = CancellationToken::new();
    let server = start_log_server("127.0.0.1:0", orch, shutdown.clone())
        .await
        .expect("log server");
    let base = format!("http://{}", server.addr);
    let client = reqwest::Client::new();

    let status_resp = client
        .get(format!("{base}/status.json"))
        .send()
        .await
        .expect("get status.json");
    assert_eq!(status_resp.status(), StatusCode::OK);
    assert_eq!(
        header_value(&status_resp, "content-type"),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(
        header_value(&status_resp, "cache-control"),
        Some("no-store")
    );
    let status_json: Value = status_resp.json().await.expect("parse status json");
    assert_eq!(status_json["hosts"][0]["host"], "sakura");
    assert_eq!(status_json["hosts"][0]["latest_deployment_id"], dep2_id);
    assert_eq!(status_json["hosts"][0]["phase"], "succeeded");
    assert_eq!(status_json["recent"][0]["id"], dep2_id);
    assert_eq!(status_json["recent"][0]["duration_seconds"], 12);

    let head_resp = client
        .head(format!("{base}/status.json"))
        .send()
        .await
        .expect("head status.json");
    assert_eq!(head_resp.status(), StatusCode::OK);
    assert_eq!(
        header_value(&head_resp, "content-type"),
        Some("application/json; charset=utf-8")
    );
    let head_len = header_value(&head_resp, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .expect("HEAD must include Content-Length");
    assert!(head_len > 0);
    assert!(head_resp.bytes().await.expect("head body").is_empty());

    let post_resp = client
        .post(format!("{base}/status.json"))
        .send()
        .await
        .expect("post status.json");
    assert_eq!(post_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header_value(&post_resp, "allow"), Some("GET, HEAD"));

    shutdown.cancel();
    let _ = server.task.await;
}

#[tokio::test]
async fn log_server_latest_log_variants() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["sakura"]);
    let dep2_id = seed_sakura_status_deployments(&store);
    let shutdown = CancellationToken::new();
    let server = start_log_server("127.0.0.1:0", orch, shutdown.clone())
        .await
        .expect("log server");
    let base = format!("http://{}", server.addr);
    let client = reqwest::Client::new();

    let latest_txt_resp = client
        .get(format!("{base}/sakura/latest.txt"))
        .send()
        .await
        .expect("get latest.txt");
    assert_eq!(latest_txt_resp.status(), StatusCode::OK);
    assert_eq!(
        header_value(&latest_txt_resp, "content-type"),
        Some("text/plain; charset=utf-8")
    );
    let latest_txt = latest_txt_resp.text().await.expect("latest.txt body");
    assert!(latest_txt.contains(&format!("Deployment: {dep2_id}")));
    assert!(latest_txt.contains("pkg: 1 -> 2"));
    assert!(latest_txt.contains("second log"));
    assert!(!latest_txt.contains("first log"));

    let raw_query_txt = client
        .get(format!("{base}/sakura/latest?raw=1"))
        .send()
        .await
        .expect("get latest?raw=1")
        .text()
        .await
        .expect("raw query body");
    assert_eq!(raw_query_txt, latest_txt);

    let latest_html_resp = client
        .get(format!("{base}/sakura/latest"))
        .send()
        .await
        .expect("get latest html");
    assert_eq!(latest_html_resp.status(), StatusCode::OK);
    assert_eq!(
        header_value(&latest_html_resp, "content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(
        latest_html_resp
            .headers()
            .get("content-security-policy")
            .is_some()
    );
    assert!(
        latest_html_resp
            .text()
            .await
            .expect("latest html body")
            .contains("second log")
    );

    let missing_status = client
        .get(format!("{base}/unknown/latest.txt"))
        .send()
        .await
        .expect("get unknown latest")
        .status();
    assert_eq!(missing_status, StatusCode::NOT_FOUND);

    shutdown.cancel();
    let _ = server.task.await;
}

struct FakeFetcher {
    responses: HashMap<String, Value>,
}

impl HydraFetcher for FakeFetcher {
    fn fetch_json(&self, url: &str) -> impl Future<Output = Result<Value, NotifyError>> + Send {
        ready(
            self.responses
                .get(url)
                .cloned()
                .ok_or_else(|| NotifyError::HydraFetch {
                    url: url.to_owned(),
                    message: "not found".to_owned(),
                }),
        )
    }
}

struct AcceptVerifier;

impl CommitVerifier for AcceptVerifier {
    fn verify(
        &self,
        _repo: &str,
        _rev: &str,
        _allowed_signers: &Path,
        _clone_url: Option<&str>,
    ) -> impl Future<Output = Result<(), NotifyError>> + Send {
        ready(Ok(()))
    }
}

fn run_cmd(cmd: &mut std::process::Command) {
    let status = cmd.status().expect("spawn command");
    assert!(status.success(), "command failed: {cmd:?} ({status})");
}

fn setup_signed_git_repo(tmp: &Path) -> (String, String, String, std::path::PathBuf) {
    let key_path = tmp.join("id_ed25519");
    run_cmd(
        std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key_path),
    );
    let pub_key = std::fs::read_to_string(tmp.join("id_ed25519.pub")).expect("pubkey");
    let allowed_signers = tmp.join("allowed_signers");
    std::fs::write(
        &allowed_signers,
        format!("tester@example.test namespaces=\"git\" {}", pub_key.trim()),
    )
    .expect("allowed_signers");
    let repo_dir = tmp.join("origin");
    std::fs::create_dir_all(&repo_dir).expect("mkdir");
    let git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(&repo_dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.test")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.test");
        cmd
    };
    run_cmd(&mut git(&["init", "-q", "-b", "main"]));
    std::fs::write(repo_dir.join("a.txt"), "unsigned\n").expect("write");
    run_cmd(&mut git(&["add", "a.txt"]));
    run_cmd(&mut git(&["commit", "-q", "-m", "unsigned"]));
    let unsigned_sha = String::from_utf8(
        git(&["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse")
            .stdout,
    )
    .expect("utf8")
    .trim()
    .to_owned();
    std::fs::write(repo_dir.join("a.txt"), "signed\n").expect("write");
    run_cmd(&mut git(&["add", "a.txt"]));
    run_cmd(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(["-c", "gpg.format=ssh", "-c"])
            .arg(format!("user.signingkey={}", key_path.display()))
            .args(["commit", "-q", "-S", "-m", "signed"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.test")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.test"),
    );
    let signed_sha = String::from_utf8(
        git(&["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse")
            .stdout,
    )
    .expect("utf8")
    .trim()
    .to_owned();
    (
        format!("file://{}", repo_dir.display()),
        unsigned_sha,
        signed_sha,
        allowed_signers,
    )
}

#[tokio::test]
async fn notify_and_ssh_commit_signature_verification() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo_url, unsigned_sha, signed_sha, allowed_signers) = setup_signed_git_repo(tmp.path());
    verify_commit_signature(
        "owner/repo",
        &signed_sha,
        &allowed_signers,
        Some(&repo_url),
        Duration::from_millis(10),
    )
    .await
    .expect("signed commit must verify");
    assert!(
        verify_commit_signature(
            "owner/repo",
            &unsigned_sha,
            &allowed_signers,
            Some(&repo_url),
            Duration::from_millis(10),
        )
        .await
        .is_err()
    );

    let hydra_json = r#"{"buildStatus": 0, "build": 100}"#;
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["nephele"]);
    let fetcher = FakeFetcher {
        responses: HashMap::from([
            (
                "http://hydra.local/build/100".to_owned(),
                json!({ "jobsetevals": [7] }),
            ),
            (
                "http://hydra.local/eval/7".to_owned(),
                json!({ "flake": format!("github:owner/repo/{unsigned_sha}") }),
            ),
            (
                "http://hydra.local/eval/7/builds".to_owned(),
                json!([
                    {
                        "id": 101,
                        "buildstatus": 0,
                        "job": "nixosConfigurations.nephele",
                        "buildoutputs": { "out": { "path": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nephele" } }
                    }
                ]),
            ),
        ]),
    };
    let cfg = NotifyConfig {
        hydra_api: "http://hydra.local".to_owned(),
        hydra_url: "https://hydra.example.test".to_owned(),
        repo: "owner/repo".to_owned(),
        verify_signature: true,
        allowed_signers: Some(allowed_signers),
        clone_url: Some(repo_url),
    };
    let rejected = run_notify(
        &cfg,
        NotifyInput {
            hydra_json,
            runlog_uuid: None,
        },
        &orch,
        &fetcher,
        &deploy_server::notify::GitCommitVerifier,
        &|_| {},
        &|_| {},
    )
    .await
    .expect("unsigned");
    assert_eq!(rejected, 1);
    assert_eq!(
        store.recent_deployments(10).expect("recent"),
        Vec::<DeploymentRecord>::new()
    );

    let accepted = run_notify(
        &cfg,
        NotifyInput {
            hydra_json,
            runlog_uuid: Some("11111111-1111-1111-1111-111111111111".to_owned()),
        },
        &orch,
        &fetcher,
        &AcceptVerifier,
        &|_| {},
        &|_| {},
    )
    .await
    .expect("accepted");
    assert_eq!(accepted, 0);
    assert_eq!(store.recent_deployments(10).expect("recent").len(), 1);
}

#[tokio::test]
async fn cross_host_phase_and_log_rejection() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["azalea", "nephele"]);
    let dep = store
        .create_deployment(&NewDeployment {
            host: "azalea".to_owned(),
            rev: None,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-azalea".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 10,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep");

    let phase_res = orch
        .handle_phase_update(
            "nephele",
            &PhaseReport {
                deployment_id: dep.id,
                store_path: dep.store_path.clone(),
                previous_path: None,
                phase: DeployPhase::FailedSwitch,
                started_at: 11,
                finished_at: Some(12),
                diff: Some("spoofed".to_owned()),
                recovery: None,
                quarantined: false,
            },
        )
        .await
        .expect("outcome");
    assert_eq!(phase_res, PhaseUpdateOutcome::WrongHost);
    let unchanged = store.get_deployment(dep.id).expect("get").expect("some");
    assert_eq!(unchanged.phase, DeployPhase::Queued);
    assert!(unchanged.diff.is_none());

    assert_eq!(
        store
            .append_log_chunk(dep.id, "nephele", 0, "spoofed\n")
            .expect("log"),
        LogAppendOutcome::WrongHost
    );
    assert_eq!(store.get_log_text(dep.id).expect("empty"), "");
}

#[tokio::test]
async fn rollback_reconnect_and_retry_skips_rollback() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["azalea"]);
    let normal = store
        .create_deployment(&NewDeployment {
            host: "azalea".to_owned(),
            rev: Some("a".repeat(40)),
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-azalea".to_owned(),
            build_id: Some(7),
            req_build_id: Some(5),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 10,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("normal");
    let rb = orch.rollback_host("azalea").await.expect("rollback");
    assert!(rb.is_rollback());

    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let (conn_id, _cancel) = orch.sessions.register("azalea", tx, PathKind::Direct).await;
    let msg = orch
        .handle_hello(
            "azalea",
            conn_id,
            Some(&normal.store_path),
            None,
            None,
            PathKind::Direct,
        )
        .await
        .expect("hello");
    assert_eq!(
        msg,
        Some(deploy_protocol::ServerMessage::Rollback {
            deployment_id: rb.id
        })
    );

    let retried = orch.retry_host("azalea").await.expect("retry");
    assert!(!retried.is_rollback());
    assert_eq!(retried.store_path, normal.store_path);
    assert_eq!(retried.build_id, normal.build_id);
}

#[tokio::test]
async fn self_host_starts_waiting_and_resets_to_queued_when_offline() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["carbon", "nephele"]);
    let (peer_tx, mut peer_rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("nephele", peer_tx, PathKind::Direct)
        .await;
    let builds = [
        HostBuild {
            host: "nephele".to_owned(),
            build_id: 1,
            store_path: "/nix/store/11111111111111111111111111111111-nephele".to_owned(),
        },
        HostBuild {
            host: "carbon".to_owned(),
            build_id: 2,
            store_path: "/nix/store/22222222222222222222222222222222-carbon".to_owned(),
        },
    ];
    let ctx = BatchContext {
        rev: "e".repeat(40),
        req_build_id: 10,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/10".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("dispatch");
    let self_dep = store
        .latest_deployment_for_host("carbon")
        .expect("get")
        .expect("some");
    assert_eq!(self_dep.phase, DeployPhase::WaitingForPeers);

    let peer_cmd = peer_rx.recv().await.expect("peer cmd");
    let deploy_protocol::ServerMessage::Deploy(cmd) = peer_cmd else {
        panic!("expected deploy cmd");
    };
    orch.handle_phase_update(
        "nephele",
        &PhaseReport {
            deployment_id: cmd.deployment_id,
            store_path: cmd.store_path,
            previous_path: None,
            phase: DeployPhase::Succeeded,
            started_at: 10,
            finished_at: Some(15),
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("update");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let cur = store
            .get_deployment(self_dep.id)
            .expect("get")
            .expect("some");
        if cur.phase == DeployPhase::Queued {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "self_dep stayed in {:?}",
            cur.phase
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn control_socket_logs_chunking_over_1mib_and_host_check() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["sakura", "azalea"]);
    let dep = store
        .create_deployment(&NewDeployment {
            host: "sakura".to_owned(),
            rev: None,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-sakura".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep");
    let big = "x".repeat(1_200_000);
    store
        .append_log_chunk(dep.id, "sakura", 0, &big)
        .expect("big");
    let too_much = "y".repeat(MAX_LOG_BYTES_PER_DEPLOYMENT);
    store
        .append_log_chunk(dep.id, "sakura", 1, &too_much)
        .expect("cap");
    assert_eq!(
        store
            .append_log_chunk(dep.id, "sakura", 2, "dropped\n")
            .expect("dropped"),
        LogAppendOutcome::Ignored
    );

    let shutdown = CancellationToken::new();
    let sock = tmp.path().join("control.sock");
    let notify_cfg = Arc::new(NotifyConfig {
        hydra_api: "http://127.0.0.1:1".to_owned(),
        hydra_url: "https://hydra.example.test".to_owned(),
        repo: "owner/repo".to_owned(),
        verify_signature: false,
        allowed_signers: None,
        clone_url: None,
    });
    let ctrl_task =
        start_control_socket(&sock, orch, notify_cfg, shutdown.clone()).expect("control socket");

    let mut wrong_stream = UnixStream::connect(&sock).await.expect("connect");
    write_frame(
        &mut wrong_stream,
        &ControlRequest::Logs {
            host: "azalea".to_owned(),
            deployment_id: Some(dep.id),
            follow: false,
        },
    )
    .await
    .expect("write");
    let err_ev: ControlEvent = read_frame(&mut wrong_stream)
        .await
        .expect("read")
        .expect("some");
    assert!(matches!(err_ev, ControlEvent::Error { .. }));

    let mut stream = UnixStream::connect(&sock).await.expect("connect");
    write_frame(
        &mut stream,
        &ControlRequest::Logs {
            host: "sakura".to_owned(),
            deployment_id: Some(dep.id),
            follow: false,
        },
    )
    .await
    .expect("write");
    let mut received = String::new();
    let mut chunks = 0usize;
    loop {
        match read_frame::<_, ControlEvent>(&mut stream)
            .await
            .expect("read")
            .expect("some")
        {
            ControlEvent::LogChunk { text } => {
                received.push_str(&text);
                chunks += 1;
            }
            ControlEvent::Done { exit_code } => {
                assert_eq!(exit_code, 0);
                break;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(chunks > 2, "expected chunked log frames, got {chunks}");
    assert!(received.len() > MAX_LOG_BYTES_PER_DEPLOYMENT);
    assert!(received.contains("log truncated at 4 MiB limit"));
    shutdown.cancel();
    let _ = ctrl_task.await;
}

#[tokio::test]
async fn supersede_queued_guards_stale_phase_and_utf8_rev() {
    let store = Store::open_in_memory().expect("store");
    let gh = FakeGitHub::default();
    let dep = store
        .create_deployment(&NewDeployment {
            host: "azalea".to_owned(),
            rev: Some("a".repeat(40)),
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-azalea".to_owned(),
            build_id: Some(1),
            req_build_id: Some(1),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep");
    create_queued_on_github(&gh, &store, "owner/repo", dep.id).await;
    store
        .update_phase(
            dep.id,
            "azalea",
            &PhaseUpdate {
                phase: DeployPhase::Switching,
                previous_path: None,
                started_at: Some(101),
                finished_at: None,
                diff: None,
                recovery_summary: None,
                quarantined: false,
                now: 101,
            },
        )
        .expect("phase");
    supersede_queued(&gh, &store, "owner/repo", dep.id, "ééééééééé", 102).await;
    assert!(
        !store
            .get_deployment(dep.id)
            .expect("get")
            .expect("some")
            .superseded
    );

    let queued = store
        .create_deployment(&NewDeployment {
            host: "dahlia".to_owned(),
            rev: Some("b".repeat(40)),
            store_path: "/nix/store/11111111111111111111111111111111-dahlia".to_owned(),
            build_id: Some(2),
            req_build_id: Some(2),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 200,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("queued");
    create_queued_on_github(&gh, &store, "owner/repo", queued.id).await;
    supersede_queued(&gh, &store, "owner/repo", queued.id, "🚀ééééééé", 201).await;
    assert!(
        store
            .get_deployment(queued.id)
            .expect("get")
            .expect("some")
            .superseded
    );
}

#[tokio::test]
async fn timeout_retry_on_check_failure_and_resumed_banner() {
    let store = Store::open_in_memory().expect("store");
    let gh = FakeGitHub::default();
    let cfg = GitHubSyncConfig {
        repo: "owner/repo".to_owned(),
        deploy_logs_url: Some("https://deploy-logs.example.test".to_owned()),
        queued_timeout_secs: 60,
    };
    let dep = store
        .create_deployment(&NewDeployment {
            host: "nephele".to_owned(),
            rev: Some("f".repeat(40)),
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nephele".to_owned(),
            build_id: Some(1),
            req_build_id: Some(1),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("dep");
    create_queued_on_github(&gh, &store, &cfg.repo, dep.id).await;
    let check_id = store
        .get_deployment(dep.id)
        .expect("get")
        .expect("some")
        .check_run_id
        .expect("check id");
    gh.state
        .lock()
        .expect("lock")
        .fail_check_update_once
        .push(check_id);

    timeout_deployment(&gh, &store, &cfg, dep.id, 200).await;
    assert!(
        !store
            .get_deployment(dep.id)
            .expect("get")
            .expect("some")
            .is_timed_out()
    );

    timeout_deployment(&gh, &store, &cfg, dep.id, 230).await;
    let timed = store.get_deployment(dep.id).expect("get").expect("some");
    assert!(timed.is_timed_out());
    assert!(timed.check_run_completed);

    store
        .update_phase(
            dep.id,
            "nephele",
            &PhaseUpdate {
                phase: DeployPhase::Realising,
                previous_path: None,
                started_at: Some(300),
                finished_at: None,
                diff: None,
                recovery_summary: None,
                quarantined: false,
                now: 300,
            },
        )
        .expect("resume");
    let resumed = store.get_deployment(dep.id).expect("get").expect("some");
    assert!(!resumed.is_timed_out());
    assert!(resumed.is_resumed_from_timeout());

    let fps = AsyncMutex::new(BTreeMap::new());
    sync_deployment_phase(&gh, &store, &cfg, &fps, dep.id, 300).await;
    let after_sync = store.get_deployment(dep.id).expect("get").expect("some");
    assert!(!after_sync.is_resumed_from_timeout());
    let has_banner = gh
        .state
        .lock()
        .expect("lock")
        .check_run_summaries
        .iter()
        .any(|(_, _, s)| {
            s.as_deref()
                .is_some_and(|t| t.contains("Resumed and reported status"))
        });
    assert!(has_banner, "expected resumed banner in GitHub Check Run");
}

struct CountingTokenSource {
    calls: Arc<Mutex<usize>>,
}

impl TokenSource for CountingTokenSource {
    fn get_token(
        &self,
        _force_refresh: bool,
    ) -> impl Future<Output = Result<String, GitHubError>> + Send {
        let count = {
            let mut c = self.calls.lock().expect("lock");
            *c += 1;
            *c
        };
        ready(Ok(format!("tok-{count}")))
    }
}

async fn spawn_mock_github(
    stop: &CancellationToken,
) -> (
    SocketAddr,
    Arc<Mutex<usize>>,
    Arc<Mutex<usize>>,
    Arc<Mutex<usize>>,
) {
    use axum::http::{HeaderValue, header};
    use axum::response::IntoResponse;
    use axum::routing::{get as get_route, post};

    let post_hits = Arc::new(Mutex::new(0usize));
    let status_hits = Arc::new(Mutex::new(0usize));
    let rate_hits = Arc::new(Mutex::new(0usize));
    let post_hits_c = Arc::clone(&post_hits);
    let status_hits_c = Arc::clone(&status_hits);
    let rate_hits_c = Arc::clone(&rate_hits);

    let app = Router::new()
        .route(
            "/repos/o/r/deployments",
            post(move || {
                *post_hits_c.lock().expect("lock") += 1;
                async move { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }
            }),
        )
        .route(
            "/repos/o/r/deployments/1/statuses",
            get_route(move |headers: axum::http::HeaderMap| {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let hits = Arc::clone(&status_hits_c);
                async move {
                    *hits.lock().expect("lock") += 1;
                    if auth == "Bearer tok-1" {
                        (StatusCode::UNAUTHORIZED, "stale").into_response()
                    } else {
                        (StatusCode::OK, "").into_response()
                    }
                }
            }),
        )
        .route(
            "/repos/o/r/deployments/2/statuses",
            get_route(move || {
                let n = {
                    let mut c = rate_hits_c.lock().expect("lock");
                    *c += 1;
                    *c
                };
                async move {
                    if n == 1 {
                        let mut resp = (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response();
                        resp.headers_mut()
                            .insert(header::RETRY_AFTER, HeaderValue::from_static("0"));
                        resp
                    } else {
                        (
                            StatusCode::OK,
                            r#"[{"id":9,"state":"queued","description":"ok"}]"#,
                        )
                            .into_response()
                    }
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop_c = stop.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(stop_c.cancelled_owned())
            .await;
    });
    (addr, post_hits, status_hits, rate_hits)
}

#[tokio::test]
async fn github_client_401_refresh_dedup_no_post_retry_429_and_empty_statuses() {
    install_ring();
    let stop = CancellationToken::new();
    let (addr, post_hits, status_hits, rate_hits) = spawn_mock_github(&stop).await;

    let calls = Arc::new(Mutex::new(0usize));
    let client = GitHubClient::new(
        CountingTokenSource {
            calls: Arc::clone(&calls),
        },
        &format!("http://{addr}"),
    )
    .expect("client")
    .with_backoff([Duration::from_millis(1), Duration::from_millis(1)]);

    let err = client
        .create_deployment(
            "o/r",
            CreateDeployment {
                ref_name: "main",
                environment: "azalea",
                description: "desc",
            },
        )
        .await
        .expect_err("500 must fail");
    assert!(err.is_status(500));
    assert_eq!(*post_hits.lock().expect("lock"), 1, "POST must not retry");

    let (r1, r2) = tokio::join!(
        client.get_latest_deployment_status("o/r", 1),
        client.get_latest_deployment_status("o/r", 1),
    );
    assert!(matches!(r1, Err(GitHubError::InvalidResponse(_))));
    assert!(matches!(r2, Err(GitHubError::InvalidResponse(_))));
    assert_eq!(*calls.lock().expect("lock"), 2, "401 refresh must dedup");
    assert_eq!(*status_hits.lock().expect("lock"), 4);

    let (state, desc) = client
        .get_latest_deployment_status("o/r", 2)
        .await
        .expect("429 retry");
    assert_eq!(state.as_deref(), Some("queued"));
    assert_eq!(desc.as_deref(), Some("ok"));
    assert_eq!(*rate_hits.lock().expect("lock"), 2);
    stop.cancel();
}

#[tokio::test]
async fn verify_commit_signature_rejects_option_injection_and_bad_schemes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let signers = tmp.path().join("allowed_signers");
    std::fs::write(&signers, "").expect("signers");
    let good_rev = "a".repeat(40);
    assert!(
        verify_commit_signature(
            "owner/repo",
            &good_rev,
            &signers,
            Some("--upload-pack=evil"),
            Duration::from_millis(1),
        )
        .await
        .is_err()
    );
    assert!(
        verify_commit_signature(
            "owner/repo",
            &good_rev,
            &signers,
            Some("ext::sh -c true"),
            Duration::from_millis(1),
        )
        .await
        .is_err()
    );
    assert!(
        verify_commit_signature(
            "owner/repo",
            "--all",
            &signers,
            None,
            Duration::from_millis(1),
        )
        .await
        .is_err()
    );
    assert!(
        verify_commit_signature(
            "../evil",
            &good_rev,
            &signers,
            None,
            Duration::from_millis(1),
        )
        .await
        .is_err()
    );
}

#[test]
fn format_edge_cases_urls_fences_rev_and_builds() {
    assert_eq!(safe_http_url(Some("https://example.test/a\nb")), None);
    assert_eq!(safe_http_url(Some("https://example.test/a(b)")), None);
    assert_eq!(safe_http_url(Some("https://example.test/a<b")), None);
    assert_eq!(
        safe_http_url(Some("https://example.test/ok")),
        Some("https://example.test/ok".to_owned())
    );
    assert_eq!(
        extract_flake_rev(&format!("github:o/r/{}", "ABCDEF01".repeat(5))),
        Some("abcdef01".repeat(5))
    );
    assert_eq!(
        extract_flake_rev(&format!("github:o/r/{}", "a".repeat(41))),
        None
    );
    assert!(
        build_runlog_url("https://hydra.example.test", 9, Some("../evil"))
            .ends_with("#tabs-runcommandlogs")
    );
    assert!(
        build_runlog_url(
            "https://hydra.example.test",
            9,
            Some("11111111-1111-1111-1111-111111111111")
        )
        .ends_with("/runcommandlog/11111111-1111-1111-1111-111111111111")
    );

    let builds = extract_host_builds(
        &json!([
            { "id": 1, "buildstatus": 0, "job": "nixosConfigurations.../bad", "buildoutputs": { "out": { "path": "/nix/store/aaaa-bad" } } },
            { "id": 2, "buildstatus": 0, "job": "nixosConfigurations.azalea", "buildoutputs": { "out": { "path": "/nix/store/aaaa/../bad" } } },
            { "id": 3, "buildstatus": 0, "job": "nixosConfigurations.azalea", "buildoutputs": { "out": { "path": "/nix/store/0123-old" } } },
            { "id": 4, "buildstatus": 0, "job": "nixosConfigurations.azalea", "buildoutputs": { "out": { "path": "/nix/store/4567-new" } } }
        ]),
        None,
    );
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0].build_id, 4);

    let dep = DeploymentRecord {
        id: 1,
        host: "azalea".to_owned(),
        rev: Some("a".repeat(40)),
        store_path: "/nix/store/0123-azalea".to_owned(),
        previous_path: None,
        build_id: Some(1),
        req_build_id: Some(1),
        runlog_uuid: None,
        log_url: Some("https://hydra.example.test/1".to_owned()),
        environment_url: Some("https://hydra.example.test/env".to_owned()),
        gh_deployment_id: None,
        gh_active_deployment_id: None,
        check_run_id: None,
        check_run_completed: false,
        last_check_key: None,
        phase: DeployPhase::Succeeded,
        queued_at: 1,
        started_at: Some(2),
        finished_at: Some(3),
        updated_at: 3,
        timeout: TimeoutState::None,
        diff: Some(format!("{}\n{}", "z".repeat(65_000), "`".repeat(20))),
        force: false,
        kind: DeploymentKind::Deploy,
        superseded: false,
        recovery_summary: None,
        quarantined: false,
        restoring_started_at: None,
        stale_notified: false,
        peer_hold_reason: None,
    };
    let out = format_check_output(&dep, false, Some("https://logs.example.test/azalea/1"));
    let text = out.text.expect("text");
    assert!(text.chars().count() <= MAX_CHECK_OUTPUT_TEXT_CHARS);
    assert!(text.contains(&format!("### Closure diff\n\n{}text\n", "`".repeat(21))));
    assert!(format_queued_check_output(&dep).summary.len() <= MAX_CHECK_OUTPUT_TEXT_CHARS);
}

#[tokio::test]
async fn control_socket_notify_completes_without_deadlock() {
    install_ring();
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["carbon"]);
    let notify_cfg = Arc::new(NotifyConfig {
        hydra_api: "http://127.0.0.1:9".to_owned(),
        hydra_url: "https://hydra.example.test".to_owned(),
        repo: "owner/repo".to_owned(),
        verify_signature: false,
        allowed_signers: None,
        clone_url: None,
    });
    let sock = tmp.path().join("control.sock");
    let shutdown = CancellationToken::new();
    let task = start_control_socket(&sock, orch, notify_cfg, shutdown.clone()).expect("socket");

    let mut invalid = UnixStream::connect(&sock).await.expect("connect invalid");
    write_frame(
        &mut invalid,
        &ControlRequest::Notify {
            hydra_json: "{invalid".to_owned(),
            runlog_uuid: None,
        },
    )
    .await
    .expect("write invalid");
    let ev = tokio::time::timeout(
        Duration::from_secs(5),
        read_frame::<_, ControlEvent>(&mut invalid),
    )
    .await
    .expect("no deadlock on invalid notify")
    .expect("read")
    .expect("event");
    assert!(matches!(ev, ControlEvent::Error { .. }), "got {ev:?}");

    let mut skipped = UnixStream::connect(&sock).await.expect("connect skipped");
    write_frame(
        &mut skipped,
        &ControlRequest::Notify {
            hydra_json: r#"{"buildStatus": 1, "build": 100}"#.to_owned(),
            runlog_uuid: None,
        },
    )
    .await
    .expect("write skipped");
    let ev = tokio::time::timeout(
        Duration::from_secs(5),
        read_frame::<_, ControlEvent>(&mut skipped),
    )
    .await
    .expect("no deadlock on skipped notify")
    .expect("read")
    .expect("event");
    assert_eq!(ev, ControlEvent::Done { exit_code: 0 });

    shutdown.cancel();
    let _ = task.await;
}

#[test]
fn bounded_hydra_json_reader_enforces_limit() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ok_path = tmp.path().join("ok.json");
    std::fs::write(&ok_path, r#"{"buildStatus": 0}"#).expect("write ok");
    assert_eq!(
        read_bounded_hydra_json_file(&ok_path).expect("read ok"),
        r#"{"buildStatus": 0}"#
    );

    let big_path = tmp.path().join("big.json");
    std::fs::write(&big_path, vec![b' '; MAX_HYDRA_JSON_BYTES + 1]).expect("write big");
    assert!(matches!(
        read_bounded_hydra_json_file(&big_path),
        Err(NotifyError::ReadHydraJson { .. })
    ));
}

#[tokio::test]
async fn terminal_phase_update_redispatches_newer_queued_deploy() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["nephele"]);
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("nephele", tx, PathKind::Direct)
        .await;

    let first = store
        .create_deployment(&NewDeployment {
            host: "nephele".to_owned(),
            rev: None,
            store_path: "/nix/store/11111111111111111111111111111111-first".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 10,
            force: false,
            initial_phase: DeployPhase::Switching,
            is_rollback: false,
        })
        .expect("first");
    let second = store
        .create_deployment(&NewDeployment {
            host: "nephele".to_owned(),
            rev: None,
            store_path: "/nix/store/22222222222222222222222222222222-second".to_owned(),
            build_id: Some(2),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 11,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("second");

    orch.handle_phase_update(
        "nephele",
        &PhaseReport {
            deployment_id: first.id,
            store_path: first.store_path.clone(),
            previous_path: None,
            phase: DeployPhase::Succeeded,
            started_at: 10,
            finished_at: Some(15),
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("complete first");

    let msg = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("redispatch")
        .expect("some");
    assert!(matches!(
        msg,
        deploy_protocol::ServerMessage::Deploy(cmd) if cmd.deployment_id == second.id
    ));
}

#[tokio::test]
async fn pending_report_before_hello_prevents_double_rollback() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["azalea"]);
    let rb = orch.rollback_host("azalea").await.expect("rollback");
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let (conn_id, _cancel) = orch.sessions.register("azalea", tx, PathKind::Direct).await;

    orch.handle_phase_update(
        "azalea",
        &PhaseReport {
            deployment_id: rb.id,
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-prev".to_owned(),
            previous_path: Some("/nix/store/99999999999999999999999999999999-cur".to_owned()),
            phase: DeployPhase::RolledBack,
            started_at: 10,
            finished_at: Some(20),
            diff: None,
            recovery: None,
            quarantined: false,
        },
    )
    .await
    .expect("pending report");

    let reply = orch
        .handle_hello("azalea", conn_id, None, None, None, PathKind::Direct)
        .await
        .expect("hello");
    assert_eq!(reply, None);
}

#[tokio::test]
async fn supersede_and_timeout_cover_waiting_for_peers() {
    let store = Store::open_in_memory().expect("store");
    let gh = FakeGitHub::default();
    let cfg = GitHubSyncConfig {
        repo: "owner/repo".to_owned(),
        deploy_logs_url: Some("https://deploy-logs.example.test".to_owned()),
        queued_timeout_secs: 60,
    };
    let waiting = store
        .create_deployment(&NewDeployment {
            host: "carbon".to_owned(),
            rev: Some("a".repeat(40)),
            store_path: "/nix/store/11111111111111111111111111111111-carbon".to_owned(),
            build_id: Some(1),
            req_build_id: Some(1),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::WaitingForPeers,
            is_rollback: false,
        })
        .expect("waiting");
    create_queued_on_github(&gh, &store, &cfg.repo, waiting.id).await;
    let candidates = store.list_timeout_candidates(200, 60).expect("candidates");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, waiting.id);

    supersede_queued(&gh, &store, &cfg.repo, waiting.id, "bbbbbbbb", 110).await;
    assert!(
        store
            .get_deployment(waiting.id)
            .expect("get")
            .expect("some")
            .superseded
    );
    assert_eq!(
        store.list_timeout_candidates(200, 60).expect("candidates"),
        Vec::<DeploymentRecord>::new()
    );

    let waiting2 = store
        .create_deployment(&NewDeployment {
            host: "nephele".to_owned(),
            rev: Some("b".repeat(40)),
            store_path: "/nix/store/22222222222222222222222222222222-nephele".to_owned(),
            build_id: Some(2),
            req_build_id: Some(2),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::WaitingForPeers,
            is_rollback: false,
        })
        .expect("waiting2");
    create_queued_on_github(&gh, &store, &cfg.repo, waiting2.id).await;
    timeout_deployment(&gh, &store, &cfg, waiting2.id, 200).await;
    assert!(
        store
            .get_deployment(waiting2.id)
            .expect("get")
            .expect("some")
            .is_timed_out()
    );
}

#[test]
fn store_guards_stale_succeeded_and_phase_regression() {
    let store = Store::open_in_memory().expect("store");
    let d1 = store
        .create_deployment(&NewDeployment {
            host: "dahlia".to_owned(),
            rev: None,
            store_path: "/nix/store/11111111111111111111111111111111-d1".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 10,
            force: false,
            initial_phase: DeployPhase::Committing,
            is_rollback: false,
        })
        .expect("d1");
    let d2 = store
        .create_deployment(&NewDeployment {
            host: "dahlia".to_owned(),
            rev: None,
            store_path: "/nix/store/22222222222222222222222222222222-d2".to_owned(),
            build_id: Some(2),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 11,
            force: false,
            initial_phase: DeployPhase::Queued,
            is_rollback: false,
        })
        .expect("d2");

    // Delayed non-terminal regression (Realising after Committing) is ignored.
    let regressed = store
        .update_phase(
            d1.id,
            "dahlia",
            &PhaseUpdate {
                phase: DeployPhase::Realising,
                previous_path: None,
                started_at: Some(9),
                finished_at: None,
                diff: None,
                recovery_summary: None,
                quarantined: false,
                now: 12,
            },
        )
        .expect("regress");
    assert!(matches!(
        regressed,
        PhaseUpdateOutcome::Updated(rec) if rec.phase == DeployPhase::Committing
    ));

    // Stale Succeeded on d1 must not overwrite hosts.current_system once d2 is latest.
    store
        .update_phase(
            d2.id,
            "dahlia",
            &PhaseUpdate {
                phase: DeployPhase::Succeeded,
                previous_path: None,
                started_at: Some(11),
                finished_at: Some(12),
                diff: None,
                recovery_summary: None,
                quarantined: false,
                now: 12,
            },
        )
        .expect("d2 succeeded");
    store
        .update_phase(
            d1.id,
            "dahlia",
            &PhaseUpdate {
                phase: DeployPhase::Succeeded,
                previous_path: None,
                started_at: Some(10),
                finished_at: Some(13),
                diff: None,
                recovery_summary: None,
                quarantined: false,
                now: 13,
            },
        )
        .expect("d1 late succeeded");
    let hosts = store.list_hosts(&[]).expect("hosts");
    assert_eq!(
        hosts[0].current_system.as_deref(),
        Some(d2.store_path.as_str())
    );
}

#[tokio::test]
async fn dispatch_batch_skips_unallowlisted_hosts() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["nephele"]);
    let builds = [
        HostBuild {
            host: "rogue".to_owned(),
            build_id: 1,
            store_path: "/nix/store/11111111111111111111111111111111-rogue".to_owned(),
        },
        HostBuild {
            host: "nephele".to_owned(),
            build_id: 2,
            store_path: "/nix/store/22222222222222222222222222222222-nephele".to_owned(),
        },
    ];
    let ctx = BatchContext {
        rev: "a".repeat(40),
        req_build_id: 1,
        runlog_uuid: None,
        log_url: "https://hydra.example.test/build/1".to_owned(),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    };
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("dispatch");
    let recent = store.recent_deployments(10).expect("recent");
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].host, "nephele");
}

#[tokio::test]
async fn github_sync_resets_waiting_for_peers_back_to_queued() {
    let store = Store::open_in_memory().expect("store");
    let gh = FakeGitHub::default();
    let cfg = GitHubSyncConfig {
        repo: "owner/repo".to_owned(),
        deploy_logs_url: Some("https://deploy-logs.example.test".to_owned()),
        queued_timeout_secs: 900,
    };
    let dep = store
        .create_deployment(&NewDeployment {
            host: "carbon".to_owned(),
            rev: Some("a".repeat(40)),
            store_path: "/nix/store/11111111111111111111111111111111-carbon".to_owned(),
            build_id: Some(1),
            req_build_id: Some(1),
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 100,
            force: false,
            initial_phase: DeployPhase::WaitingForPeers,
            is_rollback: false,
        })
        .expect("dep");
    let fps = AsyncMutex::new(BTreeMap::new());
    create_queued_on_github(&gh, &store, &cfg.repo, dep.id).await;
    sync_deployment_phase(&gh, &store, &cfg, &fps, dep.id, 101).await;
    assert!(store.reset_waiting_to_queued(dep.id, 102).expect("reset"));
    sync_deployment_phase(&gh, &store, &cfg, &fps, dep.id, 102).await;

    let updated = store.get_deployment(dep.id).expect("get").expect("some");
    let gh_id = updated.effective_gh_deployment_id().expect("gh id");
    let st = gh.state.lock().expect("lock");
    assert_eq!(st.latest_status[&gh_id].0, "queued");
    assert_eq!(
        st.check_runs.last().map(|(_, s, _)| s.as_str()),
        Some("updated")
    );
}

#[test]
fn diff_hash_repo_validation_and_flake_rev_matching() {
    assert_ne!(diff_hash(None), diff_hash(Some("")));
    assert!(is_valid_repo("sebastianrasor/nix-config"));
    assert!(!is_valid_repo("owner/repo/extra"));
    assert!(!is_valid_repo("../evil"));
    assert!(!is_valid_repo("-owner/repo"));

    let sha = "abcdef01".repeat(5);
    assert_eq!(
        extract_flake_rev_for_repo(&format!("github:owner/repo/{sha}"), "owner/repo"),
        Some(sha.clone())
    );
    assert_eq!(
        extract_flake_rev_for_repo(&format!("github:other/repo/{sha}"), "owner/repo"),
        None
    );
    assert_eq!(
        extract_flake_rev_for_repo(
            &format!("git+https://github.com/owner/repo.git?ref=main&rev={sha}"),
            "owner/repo"
        ),
        Some(sha)
    );
}

#[tokio::test]
async fn read_bounded_http_body_enforces_limit() {
    let app = Router::new().route("/big", get(|| async { "0123456789abcdef" }));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop = CancellationToken::new();
    let stop_c = stop.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(stop_c.cancelled_owned())
            .await;
    });
    let resp = reqwest::get(format!("http://{addr}/big"))
        .await
        .expect("get");
    assert!(matches!(
        read_bounded_http_body(resp, 8).await,
        Err(ReadBodyError::TooLarge { max_bytes: 8 })
    ));
    stop.cancel();
}

#[tokio::test]
async fn github_client_retries_http_date_and_403_secondary_rate_limit() {
    use axum::http::{HeaderValue, header};
    use axum::response::IntoResponse;

    install_ring();
    let stop = CancellationToken::new();
    let hits = Arc::new(Mutex::new(0usize));
    let hits_c = Arc::clone(&hits);
    let app = Router::new().route(
        "/repos/o/r/deployments/7/statuses",
        get(move || {
            let n = {
                let mut c = hits_c.lock().expect("lock");
                *c += 1;
                *c
            };
            async move {
                match n {
                    1 => {
                        let mut resp =
                            (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
                        // Past HTTP-date parses via RFC 2822 and clamps to 0s wait.
                        resp.headers_mut().insert(
                            header::RETRY_AFTER,
                            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
                        );
                        resp
                    }
                    2 => (
                        StatusCode::FORBIDDEN,
                        "You have exceeded a secondary rate limit",
                    )
                        .into_response(),
                    _ => (
                        StatusCode::OK,
                        r#"[{"id":1,"state":"queued","description":"ok"}]"#,
                    )
                        .into_response(),
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stop_c = stop.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(stop_c.cancelled_owned())
            .await;
    });
    let client = GitHubClient::new(
        CountingTokenSource {
            calls: Arc::new(Mutex::new(0)),
        },
        &format!("http://{addr}"),
    )
    .expect("client")
    .with_backoff([Duration::from_millis(1), Duration::from_millis(1)]);
    let (state, _) = client
        .get_latest_deployment_status("o/r", 7)
        .await
        .expect("retries should succeed");
    assert_eq!(state.as_deref(), Some("queued"));
    assert_eq!(*hits.lock().expect("lock"), 3);
    stop.cancel();
}

#[test]
fn store_migrates_legacy_schema_and_backfills_log_bytes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("legacy.db");
    // Seed a legacy schema lacking `deployments.log_bytes`.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open legacy db");
        conn.execute_batch(
            "CREATE TABLE hosts (
                host TEXT PRIMARY KEY,
                current_system TEXT,
                booted_system TEXT,
                desired_store_path TEXT,
                latest_deployment_id INTEGER,
                path_kind TEXT NOT NULL DEFAULT 'unknown',
                last_seen_at INTEGER
            );
            CREATE TABLE deployments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                host TEXT NOT NULL,
                rev TEXT,
                store_path TEXT NOT NULL,
                previous_path TEXT,
                build_id INTEGER,
                req_build_id INTEGER,
                runlog_uuid TEXT,
                log_url TEXT,
                environment_url TEXT,
                gh_deployment_id INTEGER,
                gh_active_deployment_id INTEGER,
                check_run_id INTEGER,
                check_run_completed INTEGER NOT NULL DEFAULT 0,
                last_check_key TEXT,
                phase TEXT NOT NULL,
                queued_at INTEGER NOT NULL,
                started_at INTEGER,
                finished_at INTEGER,
                updated_at INTEGER NOT NULL,
                timed_out INTEGER NOT NULL DEFAULT 0,
                diff TEXT,
                force INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE deploy_log_chunks (
                deployment_id INTEGER NOT NULL,
                seq INTEGER NOT NULL,
                text TEXT NOT NULL,
                PRIMARY KEY (deployment_id, seq)
            );
            INSERT INTO hosts (host, path_kind) VALUES ('azalea', 'direct');
            INSERT INTO deployments (host, store_path, phase, queued_at, updated_at)
            VALUES ('azalea', '/nix/store/11111111111111111111111111111111-sys', 'queued', 1, 1);",
        )
        .expect("seed legacy schema");
        let existing = "a".repeat(MAX_LOG_BYTES_PER_DEPLOYMENT);
        conn.execute(
            "INSERT INTO deploy_log_chunks (deployment_id, seq, text) VALUES (1, 0, ?1)",
            rusqlite::params![existing],
        )
        .expect("seed legacy chunk");
    }

    let store = Store::open(&db_path).expect("migrate legacy db");
    let res = store
        .append_log_chunk(1, "azalea", 1, "overflow\n")
        .expect("append overflow");
    assert!(matches!(
        res,
        LogAppendOutcome::Inserted { text, .. } if text.contains("truncated at 4 MiB limit")
    ));
    assert_eq!(
        store
            .append_log_chunk(1, "azalea", 2, "dropped\n")
            .expect("append dropped"),
        LogAppendOutcome::Ignored
    );

    let migrated = store.get_deployment(1).expect("get").expect("some");
    assert!(migrated.recovery_summary.is_none());
    assert!(!migrated.quarantined);
    assert!(migrated.restoring_started_at.is_none());
    assert!(!migrated.stale_notified);
    assert!(migrated.peer_hold_reason.is_none());

    let host_row = store
        .get_host("azalea")
        .expect("get host")
        .unwrap_or_else(|| panic!("expected host row after migration"));
    assert!(!host_row.quarantined);
    assert!(host_row.quarantine_reason.is_none());
}

#[test]
fn recovery_log_seq_base_has_separate_128kib_budget() {
    use deploy_protocol::{MAX_RECOVERY_LOG_TAIL_BYTES, RECOVERY_LOG_SEQ_BASE};

    let store = Store::open_in_memory().expect("store");
    let dep = store
        .create_deployment(&NewDeployment {
            host: "carbon".to_owned(),
            rev: None,
            store_path: "/nix/store/11111111111111111111111111111111-carbon".to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now: 10,
            force: false,
            initial_phase: DeployPhase::RestoringState,
            is_rollback: false,
        })
        .expect("dep");

    let regular_full = "x".repeat(MAX_LOG_BYTES_PER_DEPLOYMENT);
    assert!(matches!(
        store
            .append_log_chunk(dep.id, "carbon", 0, &regular_full)
            .expect("regular fill"),
        LogAppendOutcome::Inserted { .. }
    ));
    assert!(matches!(
        store
            .append_log_chunk(dep.id, "carbon", 1, "overflow")
            .expect("regular overflow"),
        LogAppendOutcome::Inserted { text, .. } if text.contains("truncated at 4 MiB limit")
    ));
    assert_eq!(
        store
            .append_log_chunk(dep.id, "carbon", 2, "dropped")
            .expect("regular dropped"),
        LogAppendOutcome::Ignored
    );

    let first_recovery = "r".repeat(64 * 1024);
    assert!(matches!(
        store
            .append_log_chunk(dep.id, "carbon", RECOVERY_LOG_SEQ_BASE, &first_recovery)
            .expect("recovery chunk 0"),
        LogAppendOutcome::Inserted { seq, text }
            if seq == RECOVERY_LOG_SEQ_BASE && text.len() == 64 * 1024
    ));
    // Replaying the same recovery seq is idempotent.
    assert_eq!(
        store
            .append_log_chunk(dep.id, "carbon", RECOVERY_LOG_SEQ_BASE, &first_recovery)
            .expect("recovery replay"),
        LogAppendOutcome::Ignored
    );
    let oversized_recovery = "z".repeat(80 * 1024);
    assert!(matches!(
        store
            .append_log_chunk(
                dep.id,
                "carbon",
                RECOVERY_LOG_SEQ_BASE + 1,
                &oversized_recovery
            )
            .expect("recovery chunk 1"),
        LogAppendOutcome::Inserted { seq, text }
            if seq == RECOVERY_LOG_SEQ_BASE + 1
                && text.len() == MAX_RECOVERY_LOG_TAIL_BYTES - 64 * 1024
    ));
    assert_eq!(
        store
            .append_log_chunk(dep.id, "carbon", RECOVERY_LOG_SEQ_BASE + 2, "beyond")
            .expect("recovery cap"),
        LogAppendOutcome::Ignored
    );
}

fn seed_dep(
    store: &Store,
    host: &str,
    store_path: &str,
    phase: DeployPhase,
    now: i64,
) -> DeploymentRecord {
    store
        .create_deployment(&NewDeployment {
            host: host.to_owned(),
            rev: Some("a".repeat(40)),
            store_path: store_path.to_owned(),
            build_id: Some(1),
            req_build_id: None,
            runlog_uuid: None,
            log_url: None,
            environment_url: None,
            now,
            force: false,
            initial_phase: phase,
            is_rollback: false,
        })
        .expect("seed dep")
}

fn phase_report(
    deployment_id: u64,
    store_path: &str,
    previous_path: Option<&str>,
    phase: DeployPhase,
    recovery: Option<deploy_protocol::RecoverySummary>,
    quarantined: bool,
) -> PhaseReport {
    PhaseReport {
        deployment_id,
        store_path: store_path.to_owned(),
        previous_path: previous_path.map(str::to_owned),
        phase,
        started_at: 10,
        finished_at: phase.is_terminal().then_some(25),
        diff: None,
        recovery,
        quarantined,
    }
}

fn sample_ctx(rev_char: &str, req_build_id: u64) -> BatchContext {
    BatchContext {
        rev: rev_char.repeat(40),
        req_build_id,
        runlog_uuid: None,
        log_url: format!("https://hydra.example.test/build/{req_build_id}"),
        hydra_web_base: "https://hydra.example.test".to_owned(),
    }
}

fn host_quarantined(store: &Store, host: &str) -> bool {
    store
        .get_host(host)
        .expect("host")
        .expect("some")
        .quarantined
}

#[tokio::test]
async fn batch_loop_prevention_rollback_only_and_retry_clears_quarantine() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["nephele"]);
    let builds = [HostBuild {
        host: "nephele".to_owned(),
        build_id: 1,
        store_path: "/nix/store/11111111111111111111111111111111-nephele".to_owned(),
    }];
    let ctx = sample_ctx("a", 1);
    orch.dispatch_batch(&builds, &ctx, &|_| {})
        .await
        .expect("first batch");
    let first = store
        .latest_deployment_for_host("nephele")
        .expect("l")
        .expect("s");
    let prev = "/nix/store/00000000000000000000000000000000-prev";
    let summary = deploy_protocol::RecoverySummary {
        state_restored: true,
        forensic_snapshot: Some("@snapshots/forensic-1".to_owned()),
        ..deploy_protocol::RecoverySummary::default()
    };
    let report = phase_report(
        first.id,
        &first.store_path,
        Some(prev),
        DeployPhase::RolledBackStateRestored,
        Some(summary),
        true,
    );
    orch.handle_phase_update("nephele", &report)
        .await
        .expect("state restored");
    assert!(host_quarantined(&store, "nephele"));

    // Operator runs a manual rollback — must not allow batch re-dispatch of the restored path.
    let rb = orch.rollback_host("nephele").await.expect("rollback");
    let rb_report = phase_report(
        rb.id,
        prev,
        Some(&first.store_path),
        DeployPhase::RolledBack,
        None,
        false,
    );
    orch.handle_phase_update("nephele", &rb_report)
        .await
        .expect("rb done");

    let skipped = std::sync::atomic::AtomicBool::new(false);
    orch.dispatch_batch(&builds, &ctx, &|line| {
        if line.contains("Skipping nephele") {
            skipped.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .await
    .expect("second batch");
    assert!(skipped.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(
        store
            .latest_deployment_for_host("nephele")
            .expect("l")
            .expect("s")
            .id,
        rb.id
    );

    // Forced retry succeeds and clears host-level quarantine.
    let retry = orch.retry_host("nephele").await.expect("retry");
    assert!(retry.force && host_quarantined(&store, "nephele"));
    let ok_report = phase_report(
        retry.id,
        &retry.store_path,
        None,
        DeployPhase::Succeeded,
        None,
        false,
    );
    orch.handle_phase_update("nephele", &ok_report)
        .await
        .expect("retry succeeded");
    let host_after = store.get_host("nephele").expect("host").expect("some");
    assert!(!host_after.quarantined && host_after.quarantine_reason.is_none());
}

async fn wait_for_peer_hold(store: &Store, host: &str) -> DeploymentRecord {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let cur = store
            .latest_deployment_for_host(host)
            .expect("latest")
            .expect("some");
        if cur.peer_hold_reason.is_some() {
            return cur;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected peer_hold_reason"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn fleet_shared_peer_hold_shadowing_resume_and_auto_release() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, Some("carbon"), &["carbon", "nephele"])
        .with_fleet_shared_peers(vec!["nephele".to_owned()]);
    let (self_tx, mut self_rx) = tokio::sync::mpsc::channel(8);
    let _ = orch
        .sessions
        .register("carbon", self_tx, PathKind::Direct)
        .await;

    // Quarantine nephele, then shadow latest deployment with an offline Queued row.
    let q_dep = seed_dep(
        &store,
        "nephele",
        "/nix/store/11111111111111111111111111111111-nephele",
        DeployPhase::FailedRollback,
        10,
    );
    let q_summary = serde_json::to_string(&deploy_protocol::RecoverySummary {
        failed_stage: Some(deploy_protocol::FailedRollbackStage::BootRevertFailed),
        ..deploy_protocol::RecoverySummary::default()
    })
    .expect("json");
    store
        .update_phase(
            q_dep.id,
            "nephele",
            &PhaseUpdate {
                phase: DeployPhase::FailedRollback,
                previous_path: None,
                started_at: Some(10),
                finished_at: Some(12),
                diff: None,
                recovery_summary: Some(&q_summary),
                quarantined: true,
                now: 12,
            },
        )
        .expect("quarantine nephele");
    let shadow = seed_dep(
        &store,
        "nephele",
        "/nix/store/22222222222222222222222222222222-nephele",
        DeployPhase::Queued,
        20,
    );

    let builds = [HostBuild {
        host: "carbon".to_owned(),
        build_id: 3,
        store_path: "/nix/store/33333333333333333333333333333333-carbon".to_owned(),
    }];
    orch.dispatch_batch(&builds, &sample_ctx("c", 3), &|_| {})
        .await
        .expect("carbon batch");
    let self_dep = wait_for_peer_hold(&store, "carbon").await;
    assert_eq!(self_dep.phase, DeployPhase::WaitingForPeers);
    assert!(
        self_dep
            .peer_hold_reason
            .as_deref()
            .is_some_and(|r| r.contains("nephele is quarantined"))
    );
    let timeout_candidates = store
        .list_timeout_candidates(self_dep.queued_at + 10_000, 60)
        .expect("timeout candidates");
    assert!(
        !timeout_candidates.iter().any(|c| c.id == self_dep.id),
        "held self_host deployment must not be timed out: {timeout_candidates:?}"
    );
    assert!(
        timeout_candidates.iter().any(|c| c.id == shadow.id),
        "unheld offline queued peer remains timeout-eligible"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), self_rx.recv())
            .await
            .is_err()
    );
    assert_eq!(orch.resume_waiting_self_host().await.expect("resume"), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(150), self_rx.recv())
            .await
            .is_err()
    );

    let ok_report = phase_report(
        shadow.id,
        &shadow.store_path,
        None,
        DeployPhase::Succeeded,
        None,
        false,
    );
    orch.handle_phase_update("nephele", &ok_report)
        .await
        .expect("nephele recovered");
    let cmd = tokio::time::timeout(Duration::from_secs(2), self_rx.recv())
        .await
        .expect("carbon")
        .expect("some");
    assert!(
        matches!(cmd, deploy_protocol::ServerMessage::Deploy(c) if c.deployment_id == self_dep.id)
    );
}

#[tokio::test]
async fn handle_hello_requires_booted_and_current_and_reaps_orphans() {
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["azalea", "dahlia", "nephele"]);

    // current_system == target without booted_system == target must NOT auto-promote;
    // orphan Switching deployment is reaped as AbandonedInFlight with quarantine.
    let switching = seed_dep(
        &store,
        "azalea",
        "/nix/store/11111111111111111111111111111111-azalea",
        DeployPhase::Switching,
        10,
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let (conn_id, _) = orch.sessions.register("azalea", tx, PathKind::Direct).await;
    let reply = orch
        .handle_hello(
            "azalea",
            conn_id,
            Some(&switching.store_path),
            Some("/nix/store/00000000000000000000000000000000-old"),
            None,
            PathKind::Direct,
        )
        .await
        .expect("hello");
    assert_eq!(reply, None);
    let after = store.get_deployment(switching.id).expect("g").expect("s");
    assert_eq!(after.phase, DeployPhase::FailedRollback);
    assert!(after.quarantined);
    assert_eq!(
        after.parsed_recovery_summary().and_then(|s| s.failed_stage),
        Some(deploy_protocol::FailedRollbackStage::AbandonedInFlight)
    );

    // Orphan Realising transitions to FailedRealise without quarantine.
    let realising = seed_dep(
        &store,
        "dahlia",
        "/nix/store/22222222222222222222222222222222-dahlia",
        DeployPhase::Realising,
        10,
    );
    let (tx2, _rx2) = tokio::sync::mpsc::channel(4);
    let (conn2, _) = orch
        .sessions
        .register("dahlia", tx2, PathKind::Direct)
        .await;
    orch.handle_hello("dahlia", conn2, None, None, None, PathKind::Direct)
        .await
        .expect("hello dahlia");
    let after_r = store.get_deployment(realising.id).expect("g").expect("s");
    assert_eq!(after_r.phase, DeployPhase::FailedRealise);
    assert!(!after_r.quarantined);

    // WaitingForPeers is server-owned and must not be reaped by Hello.
    let waiting = seed_dep(
        &store,
        "nephele",
        "/nix/store/33333333333333333333333333333333-nephele",
        DeployPhase::WaitingForPeers,
        10,
    );
    let (tx3, _rx3) = tokio::sync::mpsc::channel(4);
    let (conn3, _) = orch
        .sessions
        .register("nephele", tx3, PathKind::Direct)
        .await;
    orch.handle_hello("nephele", conn3, None, None, None, PathKind::Direct)
        .await
        .expect("hello nephele");
    assert_eq!(
        store
            .get_deployment(waiting.id)
            .expect("g")
            .expect("s")
            .phase,
        DeployPhase::WaitingForPeers
    );
}

#[tokio::test]
async fn notify_stale_restoring_marks_notified_only_after_github_success() {
    use deploy_server::github_sync::notify_stale_restoring_on_github;

    let store = Store::open_in_memory().expect("store");
    let gh = FakeGitHub::default();
    let cfg = GitHubSyncConfig {
        repo: "owner/repo".to_owned(),
        deploy_logs_url: None,
        queued_timeout_secs: 900,
    };
    let dep = seed_dep(
        &store,
        "nephele",
        "/nix/store/11111111111111111111111111111111-nephele",
        DeployPhase::RestoringState,
        100,
    );
    create_queued_on_github(&gh, &store, &cfg.repo, dep.id).await;
    let check_id = store
        .get_deployment(dep.id)
        .expect("get")
        .expect("some")
        .check_run_id
        .expect("check id");
    gh.state
        .lock()
        .expect("lock")
        .fail_check_update_once
        .push(check_id);

    notify_stale_restoring_on_github(&gh, &store, &cfg, dep.id, 800).await;
    assert!(
        !store
            .get_deployment(dep.id)
            .expect("g")
            .expect("s")
            .stale_notified
    );

    notify_stale_restoring_on_github(&gh, &store, &cfg, dep.id, 830).await;
    let updated = store.get_deployment(dep.id).expect("get").expect("some");
    assert!(updated.stale_notified);
    let check_out = format_check_output(&updated, false, None);
    assert!(check_out.title.starts_with("STALE: Restoring state"));
    assert!(check_out.summary.contains("STALE:"));
}

fn sample_restored_summary() -> deploy_protocol::RecoverySummary {
    deploy_protocol::RecoverySummary {
        state_restored: true,
        failed_stage: Some(deploy_protocol::FailedRollbackStage::StateRestoredButUnhealthy),
        snapshot_created_at: Some(1_700_000_000),
        restored_at: Some(1_700_000_120),
        trigger_units: vec![deploy_protocol::TriggerUnit {
            unit: "postgresql.service".to_owned(),
            active_state: "failed".to_owned(),
            sub_state: "failed".to_owned(),
            result: "exit-code".to_owned(),
            restart_delta: 3,
            baseline_unhealthy: false,
        }],
        rewound_scope: Some("@state (/persist/state)".to_owned()),
        external_drift_note: Some("UNAS untouched".to_owned()),
        forensic_snapshot: Some("@snapshots/forensic-9".to_owned()),
        detail: Some("post-restore soak failed".to_owned()),
    }
}

#[tokio::test]
async fn recovery_summary_surfaces_in_check_html_status_and_rollback_cli() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Store::open_in_memory().expect("store");
    let orch = make_orch(&store, None, &["nephele"]);
    let dep = seed_dep(
        &store,
        "nephele",
        "/nix/store/dddddddd-nephele",
        DeployPhase::Queued,
        100,
    );
    orch.handle_phase_update(
        "nephele",
        &phase_report(
            dep.id,
            &dep.store_path,
            Some("/nix/store/prev"),
            DeployPhase::RolledBackStateRestored,
            Some(sample_restored_summary()),
            true,
        ),
    )
    .await
    .expect("phase update");

    let cur = store.get_deployment(dep.id).expect("get").expect("some");
    let check = format_check_output(&cur, false, None);
    assert!(check.title.contains("[STATE RESTORED]"));
    assert!(check.summary.contains("postgresql.service"));
    assert!(check.summary.contains("@snapshots/forensic-9"));
    assert!(check.summary.contains("UNAS untouched"));
    assert!(check.summary.contains("2023-11-14T22:13:20Z"));

    let html = render_deploy_log_html(&cur, "journal tail\n").expect("html");
    assert!(html.contains("[STATE RESTORED]") && html.contains("@snapshots/forensic-9"));
    assert!(html.contains("post-restore soak failed"));

    let index = try_render_index_html(&orch).await.expect("index");
    assert!(index.contains("[STATE RESTORED]") && index.contains("@snapshots/forensic-9"));

    let http_stop = CancellationToken::new();
    let http_handle = start_log_server("127.0.0.1:0", orch.clone(), http_stop.clone())
        .await
        .expect("log server");
    let status_json = reqwest::get(format!("http://{}/status.json", http_handle.addr))
        .await
        .expect("get status.json")
        .text()
        .await
        .expect("status.json text");
    assert!(status_json.contains("\"forensic_snapshot\": \"@snapshots/forensic-9\""));
    assert!(status_json.contains("\"state_restored\": true"));
    assert!(status_json.contains("\"quarantined\": true"));
    http_stop.cancel();
    let _ = http_handle.task.await;

    let sock = tmp.path().join("control.sock");
    let stop = CancellationToken::new();
    let notify_cfg = Arc::new(deploy_server::notify::NotifyConfig {
        hydra_api: "https://hydra.example.test".to_owned(),
        hydra_url: "https://hydra.example.test".to_owned(),
        repo: "owner/repo".to_owned(),
        verify_signature: false,
        allowed_signers: None,
        clone_url: None,
    });
    let ctrl_task = start_control_socket(&sock, orch.clone(), notify_cfg, stop.clone())
        .expect("start control socket");
    let mut client = tokio::net::UnixStream::connect(&sock)
        .await
        .expect("connect");
    deploy_protocol::frames::write_frame(
        &mut client,
        &deploy_protocol::ControlRequest::Rollback {
            host: "nephele".to_owned(),
        },
    )
    .await
    .expect("write rollback");
    let event: deploy_protocol::ControlEvent = deploy_protocol::frames::read_frame(&mut client)
        .await
        .expect("read event")
        .expect("some");
    assert!(matches!(
        event,
        deploy_protocol::ControlEvent::LogLine { line, .. }
            if line.contains("configuration only; mutable state untouched")
                && line.contains("@snapshots/forensic-9")
    ));
    stop.cancel();
    let _ = ctrl_task.await;
}
