//! Offline integration tests covering notify, status, GitHub client retries, and log routes.

use std::collections::{HashMap, HashSet};
use std::future::{Future, ready};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::get;
use http_body_util::BodyExt;
use secrecy::SecretString;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use hydra_deploy::format::{is_host_meta_key, truncate_description};
use hydra_deploy::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, GitHubClient, GitHubError,
    TokenSource, UpdateCheckRun,
};
use hydra_deploy::log_server::{
    LogServerError, build_router, render_deploy_log_html, start_log_server,
};
use hydra_deploy::models::{
    Bucket, CheckOutput, CheckRunConclusion, CheckRunStatus, DeployLog, DeployMeta, DeployPhase,
    DeploymentState,
};
use hydra_deploy::nats::{NatsError, NatsStore, get_json, put_json};
use hydra_deploy::notify::{
    GitCommitVerifier, HydraFetcher, Notifier, NotifyConfig, NotifyError, SignatureVerification,
};
use hydra_deploy::status::{StatusConfig, StatusProcessor};

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SAMPLE_UUID: &str = "123e4567-e89b-12d3-a456-426614174000";
const HYDRA_URL: &str = "https://hydra.ts.rasor.us";
const HYDRA_API: &str = "http://127.0.0.1:3000";
const DEPLOY_LOGS_URL: &str = "https://deploy-logs.ts.rasor.us";
const REPO: &str = "sebastianrasor/nix-config";

#[expect(
    deprecated,
    reason = "intentionally using ring to match async-nats and avoid aws-lc-sys/CMake"
)]
fn install_test_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[derive(Clone, Default)]
struct FakeNatsState {
    buckets: HashMap<Bucket, HashMap<String, String>>,
    fail_put_buckets: HashSet<Bucket>,
    ensured: bool,
}

#[derive(Clone)]
struct FakeNatsKV {
    inner: Arc<Mutex<FakeNatsState>>,
}

impl FakeNatsKV {
    fn new() -> Self {
        let mut buckets = HashMap::new();
        for bucket in [
            Bucket::Configs,
            Bucket::Status,
            Bucket::DeployMeta,
            Bucket::DeployLogs,
        ] {
            buckets.insert(bucket, HashMap::new());
        }
        Self {
            inner: Arc::new(Mutex::new(FakeNatsState {
                buckets,
                fail_put_buckets: HashSet::new(),
                ensured: false,
            })),
        }
    }

    fn set_fail_put_bucket(&self, bucket: Bucket) {
        self.inner
            .lock()
            .expect("lock")
            .fail_put_buckets
            .insert(bucket);
    }

    fn is_ensured(&self) -> bool {
        self.inner.lock().expect("lock").ensured
    }
}

impl NatsStore for FakeNatsKV {
    fn ensure_all_buckets(&self) -> impl Future<Output = Result<(), NatsError>> + Send {
        self.inner.lock().expect("lock").ensured = true;
        ready(Ok(()))
    }

    fn get(
        &self,
        bucket: Bucket,
        key: &str,
    ) -> impl Future<Output = Result<Option<String>, NatsError>> + Send {
        let value = self
            .inner
            .lock()
            .expect("lock")
            .buckets
            .get(&bucket)
            .and_then(|b| b.get(key))
            .map(|v| v.trim_end_matches('\n').to_owned());
        ready(Ok(value))
    }

    fn put(
        &self,
        bucket: Bucket,
        key: &str,
        value: &str,
    ) -> impl Future<Output = Result<(), NatsError>> + Send {
        let mut guard = self.inner.lock().expect("lock");
        if guard.fail_put_buckets.contains(&bucket) {
            drop(guard);
            return ready(Err(NatsError::Key {
                op: "write",
                bucket,
                key: key.to_owned(),
                message: "injected failure".to_owned(),
            }));
        }
        guard
            .buckets
            .entry(bucket)
            .or_default()
            .insert(key.to_owned(), value.to_owned());
        drop(guard);
        ready(Ok(()))
    }

    fn list_host_meta_keys(&self) -> impl Future<Output = Result<Vec<String>, NatsError>> + Send {
        let keys = self
            .inner
            .lock()
            .expect("lock")
            .buckets
            .get(&Bucket::DeployMeta)
            .map(|m| m.keys().filter(|k| is_host_meta_key(k)).cloned().collect())
            .unwrap_or_default();
        ready(Ok(keys))
    }
}

#[derive(Clone, Debug)]
struct StatusRecord {
    id: u64,
    state: DeploymentState,
    description: String,
    log_url: Option<String>,
    environment_url: Option<String>,
}

#[derive(Clone, Debug)]
struct CheckRecord {
    name: String,
    head_sha: String,
    status: CheckRunStatus,
    conclusion: Option<CheckRunConclusion>,
    details_url: Option<String>,
    output: Option<CheckOutput>,
}

struct FakeGitHubInner {
    next_dep_id: u64,
    next_check_id: u64,
    next_status_id: u64,
    deployments: HashSet<u64>,
    statuses: HashMap<u64, Vec<StatusRecord>>,
    check_runs: HashMap<u64, CheckRecord>,
    call_count: usize,
    created_envs: Vec<String>,
    reject_inactive_transition: bool,
}

#[derive(Clone)]
struct FakeGitHubClient {
    inner: Arc<Mutex<FakeGitHubInner>>,
}

impl FakeGitHubClient {
    fn new(reject_inactive_transition: bool) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeGitHubInner {
                next_dep_id: 100,
                next_check_id: 500,
                next_status_id: 1000,
                deployments: HashSet::new(),
                statuses: HashMap::new(),
                check_runs: HashMap::new(),
                call_count: 0,
                created_envs: Vec::new(),
                reject_inactive_transition,
            })),
        }
    }

    fn created_envs(&self) -> Vec<String> {
        self.inner.lock().expect("lock").created_envs.clone()
    }

    fn call_count(&self) -> usize {
        self.inner.lock().expect("lock").call_count
    }

    fn deployment_count(&self) -> usize {
        self.inner.lock().expect("lock").deployments.len()
    }

    fn last_status(&self, dep_id: u64) -> StatusRecord {
        self.inner
            .lock()
            .expect("lock")
            .statuses
            .get(&dep_id)
            .and_then(|v| v.last())
            .cloned()
            .expect("status exists")
    }

    fn status_len(&self, dep_id: u64) -> usize {
        self.inner
            .lock()
            .expect("lock")
            .statuses
            .get(&dep_id)
            .map_or(0, Vec::len)
    }

    fn check_run(&self, check_id: u64) -> CheckRecord {
        self.inner
            .lock()
            .expect("lock")
            .check_runs
            .get(&check_id)
            .cloned()
            .expect("check run exists")
    }
}

impl GitHubApi for FakeGitHubClient {
    fn create_deployment(
        &self,
        _repo: &str,
        req: CreateDeployment<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> + Send {
        let mut guard = self.inner.lock().expect("lock");
        let dep_id = guard.next_dep_id;
        guard.next_dep_id += 1;
        guard.deployments.insert(dep_id);
        guard.statuses.insert(dep_id, Vec::new());
        guard.created_envs.push(req.environment.to_owned());
        guard.call_count += 1;
        drop(guard);
        ready(Ok(dep_id))
    }

    fn get_latest_deployment_status(
        &self,
        _repo: &str,
        deployment_id: u64,
    ) -> impl Future<Output = Result<(Option<DeploymentState>, Option<String>), GitHubError>> + Send
    {
        let res = self
            .inner
            .lock()
            .expect("lock")
            .statuses
            .get(&deployment_id)
            .and_then(|items| items.iter().max_by_key(|s| s.id))
            .map_or((None, None), |latest| {
                (Some(latest.state), Some(latest.description.clone()))
            });
        ready(Ok(res))
    }

    fn create_deployment_status(
        &self,
        _repo: &str,
        deployment_id: u64,
        req: CreateDeploymentStatus<'_>,
    ) -> impl Future<Output = Result<(), GitHubError>> + Send {
        let mut guard = self.inner.lock().expect("lock");
        let last_state = guard
            .statuses
            .get(&deployment_id)
            .and_then(|items| items.iter().max_by_key(|s| s.id))
            .map(|s| s.state);
        if guard.reject_inactive_transition
            && last_state == Some(DeploymentState::Inactive)
            && matches!(
                req.state,
                DeploymentState::InProgress | DeploymentState::Success | DeploymentState::Failure
            )
        {
            drop(guard);
            return ready(Err(GitHubError::Api {
                status: 422,
                message: "Cannot transition from inactive".to_owned(),
            }));
        }
        let status_id = guard.next_status_id;
        guard.next_status_id += 1;
        let desc = truncate_description(req.description, 140);
        guard
            .statuses
            .entry(deployment_id)
            .or_default()
            .push(StatusRecord {
                id: status_id,
                state: req.state,
                description: desc,
                log_url: req.log_url.map(str::to_owned),
                environment_url: req.environment_url.map(str::to_owned),
            });
        guard.call_count += 1;
        drop(guard);
        ready(Ok(()))
    }

    fn create_check_run(
        &self,
        _repo: &str,
        req: CreateCheckRun<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> + Send {
        let mut guard = self.inner.lock().expect("lock");
        let check_id = guard.next_check_id;
        guard.next_check_id += 1;
        guard.check_runs.insert(
            check_id,
            CheckRecord {
                name: req.name.to_owned(),
                head_sha: req.head_sha.to_owned(),
                status: req.status,
                conclusion: req.conclusion,
                details_url: req.details_url.map(str::to_owned),
                output: req.output,
            },
        );
        guard.call_count += 1;
        drop(guard);
        ready(Ok(check_id))
    }

    fn update_check_run(
        &self,
        _repo: &str,
        check_run_id: u64,
        req: UpdateCheckRun<'_>,
    ) -> impl Future<Output = Result<(), GitHubError>> + Send {
        let mut guard = self.inner.lock().expect("lock");
        let record = guard
            .check_runs
            .get_mut(&check_run_id)
            .expect("check run exists");
        if let Some(status) = req.status {
            record.status = status;
        }
        if let Some(conclusion) = req.conclusion {
            record.conclusion = Some(conclusion);
        }
        if let Some(details_url) = req.details_url {
            record.details_url = Some(details_url.to_owned());
        }
        if let Some(output) = req.output {
            record.output = Some(output);
        }
        guard.call_count += 1;
        drop(guard);
        ready(Ok(()))
    }
}

struct MapFetcher {
    data: HashMap<String, Value>,
}

impl MapFetcher {
    fn new(rev: &str, builds: Option<Value>) -> Self {
        let default_builds = builds.unwrap_or_else(|| {
            json!([
                {
                    "id": 902,
                    "job": "nixosConfigurations.carbon",
                    "buildstatus": 0,
                    "buildoutputs": {
                        "out": { "path": "/nix/store/cccccccc11111111-nixos-system-carbon" }
                    }
                },
                {
                    "id": 901,
                    "job": "nixosConfigurations.azalea",
                    "buildstatus": 0,
                    "buildoutputs": {
                        "out": { "path": "/nix/store/aaaaaaaa11111111-nixos-system-azalea" }
                    }
                },
                {
                    "id": 903,
                    "job": "packages.x86_64-linux.hello",
                    "buildstatus": 0,
                    "buildoutputs": {
                        "out": { "path": "/nix/store/12345678-hello" }
                    }
                },
                {
                    "id": 904,
                    "job": "nixosConfigurations.dahlia",
                    "buildstatus": 1,
                    "buildoutputs": {
                        "out": { "path": "/nix/store/dddddddd11111111-nixos-system-dahlia" }
                    }
                }
            ])
        });
        let mut data = HashMap::new();
        data.insert(
            format!("{HYDRA_API}/build/900"),
            json!({ "jobsetevals": [40, 42] }),
        );
        data.insert(
            format!("{HYDRA_API}/eval/42"),
            json!({ "flake": format!("github:{REPO}/{rev}?narHash=sha256-deadbeef") }),
        );
        data.insert(format!("{HYDRA_API}/eval/42/builds"), default_builds);
        Self { data }
    }
}

impl HydraFetcher for MapFetcher {
    fn fetch_json(&self, url: &str) -> impl Future<Output = Result<Value, NotifyError>> + Send {
        let res = self
            .data
            .get(url)
            .cloned()
            .ok_or_else(|| NotifyError::HydraFetch {
                url: url.to_owned(),
                message: "missing test fixture".to_owned(),
            });
        ready(res)
    }
}

fn make_hydra_json(tmp: &Path) -> std::path::PathBuf {
    let path = tmp.join("hydra.json");
    std::fs::write(&path, r#"{"build":900,"buildStatus":0}"#).expect("write hydra.json");
    path
}

fn status_config(deploy_logs_url: Option<&str>) -> StatusConfig {
    StatusConfig {
        repo: REPO.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        queued_timeout: 900,
        deploy_logs_url: deploy_logs_url.map(str::to_owned),
        log_server_listen: None,
    }
}

async fn seed_host(
    nats: &FakeNatsKV,
    gh: &FakeGitHubClient,
    host: &str,
    queued_at: i64,
) -> (u64, u64, String) {
    let store_path = format!("/nix/store/aaaaaaaa11111111-nixos-system-{host}");
    let dep_id = gh
        .create_deployment(
            REPO,
            CreateDeployment {
                ref_name: SHA_A,
                environment: host,
                description: &store_path,
            },
        )
        .await
        .expect("create deployment");
    let log_url = format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}");
    let env_url = format!("{HYDRA_URL}/build/901");
    gh.create_deployment_status(
        REPO,
        dep_id,
        CreateDeploymentStatus {
            state: DeploymentState::Queued,
            description: &format!("Queued for {host} (aaaaaaaa)"),
            log_url: Some(&log_url),
            environment_url: Some(&env_url),
            auto_inactive: None,
        },
    )
    .await
    .expect("create queued status");
    let check_name = format!("deploy/{host}");
    let ext_id = dep_id.to_string();
    let check_id = gh
        .create_check_run(
            REPO,
            CreateCheckRun {
                name: &check_name,
                head_sha: SHA_A,
                status: CheckRunStatus::Queued,
                conclusion: None,
                details_url: Some(&log_url),
                external_id: Some(&ext_id),
                started_at: None,
                completed_at: None,
                output: None,
            },
        )
        .await
        .expect("create check run");
    let meta = DeployMeta {
        host: Some(host.to_owned()),
        rev: Some(SHA_A.to_owned()),
        store_path: Some(store_path.clone()),
        build_id: Some(901),
        req_build_id: Some(900),
        runlog_uuid: Some(SAMPLE_UUID.to_owned()),
        log_url: Some(log_url),
        environment_url: Some(env_url),
        deployment_id: Some(dep_id),
        active_deployment_id: Some(dep_id),
        check_run_id: Some(check_id),
        check_run_completed: false,
        last_check_key: Some("queued".to_owned()),
        queued_at: Some(queued_at),
        timed_out: false,
    };
    put_json(nats, Bucket::DeployMeta, &format!("dep_{dep_id}"), &meta)
        .await
        .expect("put dep meta");
    put_json(nats, Bucket::DeployMeta, &format!("host_{host}"), &meta)
        .await
        .expect("put host meta");
    nats.put(
        Bucket::Configs,
        host,
        &format!("{store_path} {dep_id} 901\n"),
    )
    .await
    .expect("put config");
    (dep_id, check_id, store_path)
}

#[derive(Clone)]
struct RotatingTokenSource {
    calls: Arc<AtomicUsize>,
    seen_force: Arc<AtomicBool>,
}

impl TokenSource for RotatingTokenSource {
    fn get_token(
        &self,
        force_refresh: bool,
    ) -> impl Future<Output = Result<SecretString, GitHubError>> + Send {
        if force_refresh {
            self.seen_force.store(true, Ordering::SeqCst);
        }
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        ready(Ok(SecretString::from(if n == 0 {
            "expired-token"
        } else {
            "fresh-token"
        })))
    }
}

#[tokio::test]
async fn test_token_refresh_on_401() {
    install_test_crypto();
    let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_auth_handler = Arc::clone(&seen_auth);

    let app = Router::new().route(
        "/repos/test/test",
        get(move |headers: HeaderMap| {
            let seen_auth_handler = Arc::clone(&seen_auth_handler);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let mut guard = seen_auth_handler.lock().expect("lock");
                guard.push(auth);
                if guard.len() == 1 {
                    (StatusCode::UNAUTHORIZED, "Unauthorized")
                } else {
                    (StatusCode::OK, r#"{"id":123}"#)
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let seen_force = Arc::new(AtomicBool::new(false));
    let provider = RotatingTokenSource {
        calls: Arc::new(AtomicUsize::new(0)),
        seen_force: Arc::clone(&seen_force),
    };
    let client = GitHubClient::new(provider, format!("http://{addr}"))
        .expect("client")
        .with_retry_delay(Duration::ZERO);

    let res = client
        .request::<Value>(reqwest::Method::GET, "/repos/test/test", None)
        .await
        .expect("request ok");
    server.abort();

    assert_eq!(res, json!({ "id": 123 }));
    assert!(seen_force.load(Ordering::SeqCst));
    assert_eq!(
        *seen_auth.lock().expect("lock"),
        vec!["Bearer expired-token", "Bearer fresh-token"]
    );
}

#[tokio::test]
async fn test_transient_503_retry_and_422_no_retry() {
    install_test_crypto();
    let hits_503 = Arc::new(AtomicUsize::new(0));
    let hits_422 = Arc::new(AtomicUsize::new(0));
    let h503 = Arc::clone(&hits_503);
    let h422 = Arc::clone(&hits_422);

    let app = Router::new()
        .route(
            "/flaky",
            get(move || {
                let h503 = Arc::clone(&h503);
                async move {
                    if h503.fetch_add(1, Ordering::SeqCst) == 0 {
                        (StatusCode::SERVICE_UNAVAILABLE, "overloaded")
                    } else {
                        (StatusCode::OK, r#"{"ok":true}"#)
                    }
                }
            }),
        )
        .route(
            "/invalid",
            get(move || {
                let h422 = Arc::clone(&h422);
                async move {
                    h422.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::UNPROCESSABLE_ENTITY, "nope")
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let provider = RotatingTokenSource {
        calls: Arc::new(AtomicUsize::new(0)),
        seen_force: Arc::new(AtomicBool::new(false)),
    };
    let client = GitHubClient::new(provider, format!("http://{addr}"))
        .expect("client")
        .with_retry_delay(Duration::ZERO);

    let res = client
        .request::<Value>(reqwest::Method::GET, "/flaky", None)
        .await
        .expect("503 should succeed on retry");
    assert_eq!(res, json!({ "ok": true }));
    assert_eq!(hits_503.load(Ordering::SeqCst), 2);

    let err = client
        .request::<Value>(reqwest::Method::GET, "/invalid", None)
        .await
        .expect_err("422 must fail");
    assert!(err.is_status(422));
    assert_eq!(hits_422.load(Ordering::SeqCst), 1);

    server.abort();
}

#[tokio::test]
async fn test_notify_creates_deployments_carbon_last_and_skips_unchanged() {
    let tmp = TempDir::new().expect("tempdir");
    let hydra_json = make_hydra_json(tmp.path());
    let nats = FakeNatsKV::new();
    nats.put(
        Bucket::Configs,
        "azalea",
        "/nix/store/old00000-nixos-system-azalea 50 500\n",
    )
    .await
    .expect("put old config");
    let gh = FakeGitHubClient::new(false);
    let cfg = NotifyConfig {
        hydra_json_path: hydra_json,
        hydra_api: HYDRA_API.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        repo: REPO.to_owned(),
        signature_verification: SignatureVerification::Disabled,
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
    };
    let fetcher = MapFetcher::new(SHA_A, None);

    Notifier::new(&cfg, &nats, &gh, &fetcher, &GitCommitVerifier)
        .with_clock(|| 1000)
        .run()
        .await
        .expect("notify first");
    assert!(nats.is_ensured());
    assert_eq!(gh.created_envs(), vec!["azalea", "carbon"]);

    assert_eq!(
        nats.get(Bucket::Configs, "azalea")
            .await
            .expect("get")
            .as_deref(),
        Some("/nix/store/aaaaaaaa11111111-nixos-system-azalea 100 901")
    );
    assert_eq!(
        nats.get(Bucket::Configs, "carbon")
            .await
            .expect("get")
            .as_deref(),
        Some("/nix/store/cccccccc11111111-nixos-system-carbon 101 902")
    );

    let st = gh.last_status(100);
    assert_eq!(st.state, DeploymentState::Queued);
    assert_eq!(
        st.log_url.as_deref(),
        Some(format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}").as_str())
    );
    assert_eq!(
        st.environment_url.as_deref(),
        Some(format!("{HYDRA_URL}/build/901").as_str())
    );
    assert!(st.description.contains("azalea"));

    let check = gh.check_run(500);
    assert_eq!(check.name, "deploy/azalea");
    assert_eq!(check.status, CheckRunStatus::Queued);
    assert_eq!(check.head_sha, SHA_A);

    let call_count = gh.call_count();
    Notifier::new(&cfg, &nats, &gh, &fetcher, &GitCommitVerifier)
        .with_clock(|| 1010)
        .run()
        .await
        .expect("notify second");
    assert_eq!(gh.call_count(), call_count);
}

async fn seed_host_in_state(
    nats: &FakeNatsKV,
    gh: &FakeGitHubClient,
    host: &str,
    state: DeploymentState,
) {
    let dep_id = gh
        .create_deployment(
            REPO,
            CreateDeployment {
                ref_name: SHA_A,
                environment: host,
                description: "old",
            },
        )
        .await
        .expect("dep");
    gh.create_deployment_status(
        REPO,
        dep_id,
        CreateDeploymentStatus {
            state,
            description: &format!("old {state}"),
            log_url: None,
            environment_url: None,
            auto_inactive: None,
        },
    )
    .await
    .expect("status");
    let check_name = format!("deploy/{host}");
    let check_id = gh
        .create_check_run(
            REPO,
            CreateCheckRun {
                name: &check_name,
                head_sha: SHA_A,
                status: if state == DeploymentState::Queued {
                    CheckRunStatus::Queued
                } else {
                    CheckRunStatus::InProgress
                },
                conclusion: None,
                details_url: None,
                external_id: None,
                started_at: None,
                completed_at: None,
                output: None,
            },
        )
        .await
        .expect("check");
    let meta = DeployMeta {
        host: Some(host.to_owned()),
        rev: Some(SHA_A.to_owned()),
        store_path: Some(format!("/nix/store/old-{host}")),
        deployment_id: Some(dep_id),
        active_deployment_id: Some(dep_id),
        check_run_id: Some(check_id),
        check_run_completed: matches!(
            state,
            DeploymentState::Success | DeploymentState::Failure | DeploymentState::Inactive
        ),
        log_url: Some(format!("{HYDRA_URL}/build/100/runcommandlog/{SAMPLE_UUID}")),
        environment_url: Some(format!("{HYDRA_URL}/build/101")),
        ..Default::default()
    };
    put_json(nats, Bucket::DeployMeta, &format!("dep_{dep_id}"), &meta)
        .await
        .expect("put dep meta");
    put_json(nats, Bucket::DeployMeta, &format!("host_{host}"), &meta)
        .await
        .expect("put host meta");
    nats.put(
        Bucket::Configs,
        host,
        &format!("/nix/store/old-{host} {dep_id} 101\n"),
    )
    .await
    .expect("put config");
}

#[tokio::test]
async fn test_notify_supersedes_only_queued_previous_deployments() {
    let tmp = TempDir::new().expect("tempdir");
    let hydra_json = make_hydra_json(tmp.path());
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);

    let states = [
        ("azalea", DeploymentState::Queued),
        ("dahlia", DeploymentState::InProgress),
        ("nephele", DeploymentState::Success),
        ("sakura", DeploymentState::Failure),
        ("carbon", DeploymentState::Inactive),
    ];
    for (host, state) in states {
        seed_host_in_state(&nats, &gh, host, state).await;
    }

    let new_builds: Vec<Value> = states
        .iter()
        .enumerate()
        .map(|(i, (host, _))| {
            json!({
                "id": 910 + i,
                "job": format!("nixosConfigurations.{host}"),
                "buildstatus": 0,
                "buildoutputs": {
                    "out": { "path": format!("/nix/store/new0000{i}-nixos-system-{host}") }
                }
            })
        })
        .collect();

    let cfg = NotifyConfig {
        hydra_json_path: hydra_json,
        hydra_api: HYDRA_API.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        repo: REPO.to_owned(),
        signature_verification: SignatureVerification::Disabled,
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
    };
    let fetcher = MapFetcher::new(SHA_B, Some(Value::Array(new_builds)));
    Notifier::new(&cfg, &nats, &gh, &fetcher, &GitCommitVerifier)
        .with_clock(|| 2000)
        .run()
        .await
        .expect("notify");

    let azalea_last = gh.last_status(100);
    assert_eq!(azalea_last.state, DeploymentState::Inactive);
    assert!(azalea_last.description.contains(&SHA_B[..8]));
    assert_eq!(
        gh.check_run(500).conclusion,
        Some(CheckRunConclusion::Skipped)
    );

    for (dep_id, expected_last) in [
        (101, DeploymentState::InProgress),
        (102, DeploymentState::Success),
        (103, DeploymentState::Failure),
        (104, DeploymentState::Inactive),
    ] {
        assert_eq!(gh.last_status(dep_id).state, expected_last);
        assert_eq!(gh.status_len(dep_id), 1);
    }
}

fn run_cmd(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().expect("run cmd");
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn commit_signed_file(work_s: &str, key_s: &str, content: &str, message: &str) -> String {
    std::fs::write(Path::new(work_s).join("f.txt"), content).expect("write");
    run_cmd("git", &["-C", work_s, "add", "f.txt"]);
    run_cmd(
        "git",
        &[
            "-C",
            work_s,
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={key_s}"),
            "commit",
            "-q",
            "-S",
            "-m",
            message,
        ],
    );
    run_cmd("git", &["-C", work_s, "rev-parse", "HEAD"])
}

#[tokio::test]
async fn test_notify_signature_verification() {
    let tmp = TempDir::new().expect("tempdir");
    let origin = tmp.path().join("origin.git");
    let work = tmp.path().join("work");
    let allowed = tmp.path().join("allowed_signers");
    let good_key = tmp.path().join("good");
    let bad_key = tmp.path().join("bad");

    let origin_s = origin.to_str().expect("utf8");
    let work_s = work.to_str().expect("utf8");
    let good_s = good_key.to_str().expect("utf8");
    let bad_s = bad_key.to_str().expect("utf8");

    run_cmd(
        "ssh-keygen",
        &["-q", "-t", "ed25519", "-N", "", "-f", good_s],
    );
    run_cmd(
        "ssh-keygen",
        &["-q", "-t", "ed25519", "-N", "", "-f", bad_s],
    );
    let good_pub = std::fs::read_to_string(tmp.path().join("good.pub")).expect("read pub");
    std::fs::write(
        &allowed,
        format!(
            "sebastian@rasor.us namespaces=\"git\" {}\n",
            good_pub.trim()
        ),
    )
    .expect("write allowed_signers");

    run_cmd("git", &["init", "--bare", "-q", origin_s]);
    run_cmd("git", &["init", "-q", work_s]);
    run_cmd("git", &["-C", work_s, "config", "user.name", "Test"]);
    run_cmd(
        "git",
        &["-C", work_s, "config", "user.email", "sebastian@rasor.us"],
    );

    let good_sha = commit_signed_file(work_s, good_s, "signed\n", "good commit");
    let bad_sha = commit_signed_file(work_s, bad_s, "bad\n", "bad commit");
    run_cmd(
        "git",
        &["-C", work_s, "push", "-q", origin_s, "HEAD:refs/heads/main"],
    );

    let hydra_json = make_hydra_json(tmp.path());
    let cfg = NotifyConfig {
        hydra_json_path: hydra_json,
        hydra_api: HYDRA_API.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        repo: REPO.to_owned(),
        signature_verification: SignatureVerification::Enabled {
            allowed_signers: allowed,
            clone_url: Some(origin_s.to_owned()),
        },
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
    };

    let good_nats = FakeNatsKV::new();
    let good_gh = FakeGitHubClient::new(false);
    let good_fetcher = MapFetcher::new(&good_sha, None);
    Notifier::new(
        &cfg,
        &good_nats,
        &good_gh,
        &good_fetcher,
        &GitCommitVerifier,
    )
    .with_clock(|| 1000)
    .run()
    .await
    .expect("signed commit should verify");

    let bad_nats = FakeNatsKV::new();
    let bad_gh = FakeGitHubClient::new(false);
    let bad_fetcher = MapFetcher::new(&bad_sha, None);
    let err = Notifier::new(&cfg, &bad_nats, &bad_gh, &bad_fetcher, &GitCommitVerifier)
        .with_clock(|| 1000)
        .run()
        .await
        .expect_err("untrusted commit must fail");
    assert!(matches!(err, NotifyError::Signature(msg) if msg.contains(&bad_sha)));
}

#[tokio::test]
async fn test_notify_nats_publish_failure_marks_error_and_check_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let hydra_json = make_hydra_json(tmp.path());
    let nats = FakeNatsKV::new();
    nats.set_fail_put_bucket(Bucket::Configs);
    let gh = FakeGitHubClient::new(false);
    let cfg = NotifyConfig {
        hydra_json_path: hydra_json,
        hydra_api: HYDRA_API.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        repo: REPO.to_owned(),
        signature_verification: SignatureVerification::Disabled,
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
    };
    let fetcher = MapFetcher::new(SHA_A, None);

    let err = Notifier::new(&cfg, &nats, &gh, &fetcher, &GitCommitVerifier)
        .with_clock(|| 1000)
        .run()
        .await
        .expect_err("publish failure must return error");
    assert!(matches!(
        err,
        NotifyError::PublishFailed { failed_hosts } if failed_hosts == vec!["azalea", "carbon"]
    ));
    assert_eq!(gh.last_status(100).state, DeploymentState::Error);
    assert_eq!(gh.check_run(500).status, CheckRunStatus::Completed);
    assert_eq!(
        gh.check_run(500).conclusion,
        Some(CheckRunConclusion::Failure)
    );
}

async fn assert_phase_transitions(
    processor: &mut StatusProcessor<'_, FakeGitHubClient, FakeNatsKV>,
    nats: &FakeNatsKV,
    gh: &FakeGitHubClient,
    dep_id: u64,
    check_id: u64,
    store_path: &str,
) {
    let phases = [
        (
            DeployPhase::WaitingForPeers,
            "in_progress",
            "Waiting for peers",
        ),
        (
            DeployPhase::Realising,
            "in_progress",
            "Realising closure on carbon",
        ),
        (
            DeployPhase::Switching,
            "in_progress",
            "Running nixos-rebuild switch on carbon",
        ),
    ];
    for (phase, raw_state, expected_desc) in phases {
        put_json(
            nats,
            Bucket::DeployLogs,
            &format!("carbon_{dep_id}"),
            &DeployLog {
                host: Some("carbon".to_owned()),
                store_path: Some(store_path.to_owned()),
                previous_path: Some("/nix/store/old00000-nixos-system-carbon".to_owned()),
                phase: Some(phase.clone()),
                started_at: Some(1000),
                finished_at: None,
                diff: Some(String::new()),
                log: Some(format!("PRIVATE_LOG_{phase}\n")),
            },
        )
        .await
        .expect("put deploy log");
        let ok = processor
            .handle_status_line(&format!("{raw_state} {store_path} {dep_id} 901"))
            .await;
        assert!(ok);
        assert!(gh.last_status(dep_id).description.contains(expected_desc));
        assert_eq!(gh.check_run(check_id).status, CheckRunStatus::InProgress);
    }
}

#[tokio::test]
async fn test_status_normal_phases() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let (dep_id, check_id, store_path) = seed_host(&nats, &gh, "carbon", 1000).await;
    let cfg = status_config(Some(DEPLOY_LOGS_URL));
    let mut processor = StatusProcessor::new(&cfg, &gh, &nats).with_clock(|| 1005);

    assert!(
        processor
            .handle_status_line(&format!("in_progress {store_path} {dep_id} 901"))
            .await
    );
    let hydra_runlog = format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}");
    assert_eq!(
        gh.last_status(dep_id).log_url.as_deref(),
        Some(hydra_runlog.as_str())
    );
    assert_eq!(
        gh.check_run(check_id).details_url.as_deref(),
        Some(hydra_runlog.as_str())
    );

    assert_phase_transitions(&mut processor, &nats, &gh, dep_id, check_id, &store_path).await;

    put_json(
        &nats,
        Bucket::DeployLogs,
        &format!("carbon_{dep_id}"),
        &DeployLog {
            host: Some("carbon".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old00000-nixos-system-carbon".to_owned()),
            phase: Some(DeployPhase::Succeeded),
            started_at: Some(1000),
            finished_at: Some(1025),
            diff: Some("[U+] foo 1.0 -> 2.0\n".to_owned()),
            log: Some("SECRET_SWITCH_OUTPUT\n".to_owned()),
        },
    )
    .await
    .expect("put deploy log");
    processor = processor.with_clock(|| 1025);
    assert!(
        processor
            .handle_status_line(&format!("succeeded {store_path} {dep_id} 901"))
            .await
    );

    let expected_switch_url = format!("{DEPLOY_LOGS_URL}/carbon/{dep_id}");
    assert_eq!(gh.last_status(dep_id).state, DeploymentState::Success);
    assert_eq!(
        gh.last_status(dep_id).log_url.as_deref(),
        Some(expected_switch_url.as_str())
    );
    assert!(gh.last_status(dep_id).description.contains("25s"));
    let check = gh.check_run(check_id);
    assert_eq!(check.status, CheckRunStatus::Completed);
    assert_eq!(check.conclusion, Some(CheckRunConclusion::Success));
    assert_eq!(
        check.details_url.as_deref(),
        Some(expected_switch_url.as_str())
    );
    let output = check.output.expect("output");
    let text = output.text.expect("text");
    assert!(text.contains("foo 1.0 -> 2.0"));
    assert!(!text.contains("SECRET_SWITCH_OUTPUT"));
    assert!(output.summary.contains(&expected_switch_url));
    assert!(text.contains(&expected_switch_url));
    assert!(output.summary.contains(&hydra_runlog));
}

#[tokio::test]
async fn test_timeout_marks_inactive_and_skips_active_hosts() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let (dep_idle, check_idle, _) = seed_host(&nats, &gh, "azalea", 1000).await;
    let (dep_active, check_active, path_active) = seed_host(&nats, &gh, "dahlia", 1000).await;
    nats.put(
        Bucket::Status,
        "dahlia",
        &format!("in_progress {path_active} {dep_active} 901\n"),
    )
    .await
    .expect("put active status");

    let cfg = status_config(None);
    let mut processor = StatusProcessor::new(&cfg, &gh, &nats).with_clock(|| 1899);
    assert_eq!(processor.check_queued_timeouts().await, 0);

    processor = processor.with_clock(|| 1900);
    assert_eq!(processor.check_queued_timeouts().await, 1);

    assert_eq!(gh.last_status(dep_idle).state, DeploymentState::Inactive);
    assert_eq!(
        gh.check_run(check_idle).conclusion,
        Some(CheckRunConclusion::Skipped)
    );
    let meta: DeployMeta = get_json(&nats, Bucket::DeployMeta, "host_azalea")
        .await
        .expect("meta");
    assert!(meta.timed_out);
    assert!(
        nats.get(Bucket::Configs, "azalea")
            .await
            .expect("get")
            .is_some()
    );

    assert_eq!(gh.last_status(dep_active).state, DeploymentState::Queued);
    assert_eq!(gh.check_run(check_active).conclusion, None);
}

#[tokio::test]
async fn test_wakeup_after_timeout_same_deployment_and_new_check_run() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let (dep_id, old_check_id, store_path) = seed_host(&nats, &gh, "azalea", 1000).await;
    let cfg = status_config(None);
    let mut processor = StatusProcessor::new(&cfg, &gh, &nats).with_clock(|| 2000);

    processor.check_queued_timeouts().await;
    assert_eq!(gh.last_status(dep_id).state, DeploymentState::Inactive);
    assert_eq!(
        gh.check_run(old_check_id).conclusion,
        Some(CheckRunConclusion::Skipped)
    );

    put_json(
        &nats,
        Bucket::DeployLogs,
        &format!("azalea_{dep_id}"),
        &DeployLog {
            host: Some("azalea".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old-azalea".to_owned()),
            phase: Some(DeployPhase::Switching),
            started_at: Some(5000),
            finished_at: None,
            diff: Some(String::new()),
            log: Some("switching\n".to_owned()),
        },
    )
    .await
    .expect("put deploy log");
    processor = processor.with_clock(|| 5005);
    assert!(
        processor
            .handle_status_line(&format!("in_progress {store_path} {dep_id} 901"))
            .await
    );
    assert_eq!(gh.last_status(dep_id).state, DeploymentState::InProgress);
    let new_meta: DeployMeta = get_json(&nats, Bucket::DeployMeta, &format!("dep_{dep_id}"))
        .await
        .expect("meta");
    let new_check_id = new_meta.check_run_id.expect("new check id");
    assert_ne!(new_check_id, old_check_id);
    assert_eq!(
        gh.check_run(new_check_id).status,
        CheckRunStatus::InProgress
    );
    assert!(
        gh.check_run(new_check_id)
            .output
            .expect("output")
            .summary
            .contains("offline timeout")
    );

    put_json(
        &nats,
        Bucket::DeployLogs,
        &format!("azalea_{dep_id}"),
        &DeployLog {
            host: Some("azalea".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old-azalea".to_owned()),
            phase: Some(DeployPhase::Succeeded),
            started_at: Some(5000),
            finished_at: Some(5012),
            diff: Some(String::new()),
            log: Some("ok\n".to_owned()),
        },
    )
    .await
    .expect("put deploy log");
    processor = processor.with_clock(|| 5012);
    assert!(
        processor
            .handle_status_line(&format!("succeeded {store_path} {dep_id} 901"))
            .await
    );
    assert_eq!(gh.last_status(dep_id).state, DeploymentState::Success);
    assert_eq!(gh.check_run(new_check_id).status, CheckRunStatus::Completed);
    assert_eq!(
        gh.check_run(new_check_id).conclusion,
        Some(CheckRunConclusion::Success)
    );
    assert_eq!(gh.deployment_count(), 1);
}

#[tokio::test]
async fn test_wakeup_after_timeout_422_creates_replacement_deployment() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(true);
    let (dep_id, _, store_path) = seed_host(&nats, &gh, "azalea", 1000).await;
    let cfg = status_config(Some(DEPLOY_LOGS_URL));
    let mut processor = StatusProcessor::new(&cfg, &gh, &nats).with_clock(|| 2000);

    processor.check_queued_timeouts().await;
    put_json(
        &nats,
        Bucket::DeployLogs,
        &format!("azalea_{dep_id}"),
        &DeployLog {
            host: Some("azalea".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old-azalea".to_owned()),
            phase: Some(DeployPhase::Switching),
            started_at: Some(5000),
            finished_at: None,
            diff: Some(String::new()),
            log: Some("switching\n".to_owned()),
        },
    )
    .await
    .expect("put deploy log");
    processor = processor.with_clock(|| 5005);
    assert!(
        processor
            .handle_status_line(&format!("in_progress {store_path} {dep_id} 901"))
            .await
    );
    let meta_after: DeployMeta = get_json(&nats, Bucket::DeployMeta, &format!("dep_{dep_id}"))
        .await
        .expect("meta");
    let replacement_id = meta_after.active_deployment_id.expect("replacement");
    assert_ne!(replacement_id, dep_id);
    let expected_switch_url = format!("{DEPLOY_LOGS_URL}/azalea/{dep_id}");
    assert_eq!(
        gh.last_status(replacement_id).state,
        DeploymentState::InProgress
    );
    assert_eq!(
        gh.last_status(replacement_id).log_url.as_deref(),
        Some(expected_switch_url.as_str())
    );

    processor = processor.with_clock(|| 5015);
    assert!(
        processor
            .handle_status_line(&format!("succeeded {store_path} {dep_id} 901"))
            .await
    );
    assert_eq!(
        gh.last_status(replacement_id).state,
        DeploymentState::Success
    );
    assert_eq!(
        gh.last_status(replacement_id).log_url.as_deref(),
        Some(expected_switch_url.as_str())
    );
    assert_eq!(gh.deployment_count(), 2);
}

#[tokio::test]
async fn test_legacy_status_without_meta_and_dedup() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let dep_id = gh
        .create_deployment(
            REPO,
            CreateDeployment {
                ref_name: SHA_A,
                environment: "nephele",
                description: "legacy",
            },
        )
        .await
        .expect("dep");
    let cfg = status_config(None);
    let mut processor = StatusProcessor::new(&cfg, &gh, &nats).with_clock(|| 1000);
    let line = format!("succeeded /nix/store/12345678-nixos-system-nephele {dep_id} 777");
    assert!(processor.handle_status_line(&line).await);
    assert_eq!(gh.last_status(dep_id).state, DeploymentState::Success);
    assert_eq!(
        gh.last_status(dep_id).log_url.as_deref(),
        Some(format!("{HYDRA_URL}/build/777").as_str())
    );

    let calls_before = gh.call_count();
    processor = processor.with_clock(|| 1001);
    assert!(processor.handle_status_line(&line).await);
    assert_eq!(gh.call_count(), calls_before);
}

async fn setup_log_router() -> Router {
    let nats = FakeNatsKV::new();
    let meta = DeployMeta {
        host: Some("carbon".to_owned()),
        rev: Some(SHA_A.to_owned()),
        store_path: Some("/nix/store/cccccccc11111111-nixos-system-carbon".to_owned()),
        deployment_id: Some(100),
        active_deployment_id: Some(100),
        log_url: Some(format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}")),
        environment_url: Some(format!("{HYDRA_URL}/build/902")),
        last_check_key: Some("success:succeeded:1025".to_owned()),
        timed_out: false,
        ..Default::default()
    };
    put_json(&nats, Bucket::DeployMeta, "dep_100", &meta)
        .await
        .expect("put dep meta");
    put_json(&nats, Bucket::DeployMeta, "host_carbon", &meta)
        .await
        .expect("put host meta");
    put_json(
        &nats,
        Bucket::DeployLogs,
        "carbon_100",
        &DeployLog {
            host: Some("carbon".to_owned()),
            store_path: Some("/nix/store/cccccccc11111111-nixos-system-carbon".to_owned()),
            previous_path: Some("/nix/store/old00000-nixos-system-carbon".to_owned()),
            phase: Some(DeployPhase::Succeeded),
            started_at: Some(1000),
            finished_at: Some(1025),
            diff: Some("\x1b[32m[U+]\x1b[0m foo 1.0 -> 2.0\n".to_owned()),
            log: Some("\x1b[31m<script>alert(1)</script>\x1b[0m\nswitch done\n".to_owned()),
        },
    )
    .await
    .expect("put deploy log");
    build_router(nats)
}

async fn send_request(app: &Router, method: &str, uri: &str) -> (StatusCode, HeaderMap, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("build request");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    (status, headers, body)
}

#[tokio::test]
async fn test_log_server_healthz_and_index() {
    let app = setup_log_router().await;

    let (status, headers, body) = send_request(&app, "GET", "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(body, "ok\n");

    let (status, headers, body) = send_request(&app, "GET", "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/html")
    );
    assert!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("default-src 'none'; style-src 'unsafe-inline'")
    );
    assert!(body.contains(r#"href="/carbon/100""#));
    assert!(body.contains("succeeded"));
}

#[tokio::test]
async fn test_log_server_html_and_raw_deploy_log() {
    let app = setup_log_router().await;

    let (status, headers, body) = send_request(&app, "GET", "/carbon/100").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/html")
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(
        headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("default-src 'none'; style-src 'unsafe-inline'")
    );
    assert!(!body.contains("<script>alert(1)</script>"));
    assert!(body.contains("&#60;script&#62;alert(1)&#60;/script&#62;"));
    assert!(!body.contains("\x1b["));
    assert!(body.contains("foo 1.0 -&#62; 2.0"));
    assert!(body.contains("switch done"));
    assert!(body.contains(&format!("{HYDRA_URL}/build/902")));
    assert!(body.contains(&format!(
        "{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}"
    )));
    assert!(body.contains(r#"href="/carbon/100.txt""#));

    let escaped = render_deploy_log_html(
        "carbon",
        100,
        &DeployLog {
            log: Some(r#"a & b < c > d "e" 'f'"#.to_owned()),
            ..Default::default()
        },
        Some(&DeployMeta {
            environment_url: Some("https://hydra.ts.rasor.us/build/902?a=1&b=2".to_owned()),
            log_url: Some("javascript:alert(1)".to_owned()),
            ..Default::default()
        }),
    )
    .expect("render html");
    assert!(escaped.contains("a &#38; b &#60; c &#62; d &#34;e&#34; &#39;f&#39;"));
    assert!(escaped.contains(r#"href="https://hydra.ts.rasor.us/build/902?a=1&#38;b=2""#));
    assert!(!escaped.contains("javascript:"));

    for raw_path in [
        "/carbon/100.txt",
        "/carbon/100?raw=1",
        "/carbon/100?raw=1&other=2",
    ] {
        let (status, headers, body) = send_request(&app, "GET", raw_path).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/plain")
        );
        assert!(!body.contains("\x1b["));
        assert!(body.contains("foo 1.0 -> 2.0"));
        assert!(body.contains("<script>alert(1)</script>"));
        assert!(body.contains("switch done"));
    }
}

#[tokio::test]
async fn test_log_server_not_found_and_method_not_allowed() {
    let app = setup_log_router().await;

    for bad_path in [
        "/carbon/999",
        "/../etc/passwd",
        "/carbon/abc",
        "/a/b/c",
        "/carbon//100",
        "//carbon/100",
    ] {
        let (status, _, _) = send_request(&app, "GET", bad_path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "path: {bad_path}");
    }

    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let (status, headers, _) = send_request(&app, method, "/carbon/100").await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "method: {method}");
        assert!(
            headers.contains_key(header::ALLOW),
            "missing Allow header for {method}"
        );
    }
}

#[tokio::test]
async fn test_log_server_bind_shutdown_and_invalid_addr() {
    let nats = FakeNatsKV::new();
    let token = CancellationToken::new();

    let err = start_log_server("127.0.0.1", nats.clone(), token.clone())
        .await
        .expect_err("missing port must fail");
    assert!(matches!(err, LogServerError::Bind { .. }));

    let handle = start_log_server("127.0.0.1:0", nats, token.clone())
        .await
        .expect("bind ephemeral port");
    assert_ne!(handle.addr.port(), 0);
    token.cancel();
    handle.task.await.expect("graceful shutdown");
}
