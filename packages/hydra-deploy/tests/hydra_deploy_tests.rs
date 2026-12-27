//! Offline integration and unit tests mirroring the original Python test suite.

use std::collections::{HashMap, HashSet};
use std::future::{Future, ready};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use hydra_deploy::format::{
    build_runlog_url, detect_runlog_uuid, format_check_output, format_status_description,
    is_host_meta_key, safe_http_url, strip_ansi, truncate_description,
};
use hydra_deploy::github::{
    CreateCheckRun, CreateDeployment, CreateDeploymentStatus, GitHubApi, GitHubClient, GitHubError,
    TokenSource, UpdateCheckRun,
};
use hydra_deploy::log_server::{parse_listen_addr, render_deploy_log_html, start_log_server};
use hydra_deploy::models::{CheckOutput, DeployLog, DeployMeta};
use hydra_deploy::nats::{NatsError, NatsStore, get_json, put_json};
use hydra_deploy::notify::{
    GitCommitVerifier, HydraFetcher, NotifyConfig, NotifyError, run_notify,
};
use hydra_deploy::status::{ReportedMap, check_queued_timeouts, handle_status_line};

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[allow(deprecated)]
fn install_test_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SAMPLE_UUID: &str = "123e4567-e89b-12d3-a456-426614174000";
const HYDRA_URL: &str = "https://hydra.ts.rasor.us";
const HYDRA_API: &str = "http://127.0.0.1:3000";
const DEPLOY_LOGS_URL: &str = "https://deploy-logs.ts.rasor.us";
const REPO: &str = "sebastianrasor/nix-config";

#[derive(Clone, Default)]
struct FakeNatsState {
    buckets: HashMap<String, HashMap<String, String>>,
    fail_put_buckets: HashSet<String>,
    ensured: bool,
}

#[derive(Clone)]
struct FakeNatsKV {
    inner: Arc<Mutex<FakeNatsState>>,
}

impl FakeNatsKV {
    fn new() -> Self {
        let mut buckets = HashMap::new();
        for name in ["configs", "status", "deploy_meta", "deploy_logs"] {
            buckets.insert(name.to_owned(), HashMap::new());
        }
        Self {
            inner: Arc::new(Mutex::new(FakeNatsState {
                buckets,
                fail_put_buckets: HashSet::new(),
                ensured: false,
            })),
        }
    }

    fn set_fail_put_bucket(&self, bucket: &str) {
        self.inner
            .lock()
            .expect("lock")
            .fail_put_buckets
            .insert(bucket.to_owned());
    }

    fn is_ensured(&self) -> bool {
        self.inner.lock().expect("lock").ensured
    }
}

impl NatsStore for FakeNatsKV {
    fn ensure_all_buckets(&self) -> impl Future<Output = Result<(), NatsError>> {
        self.inner.lock().expect("lock").ensured = true;
        ready(Ok(()))
    }

    fn get(&self, bucket: &str, key: &str) -> impl Future<Output = Option<String>> {
        let value = self
            .inner
            .lock()
            .expect("lock")
            .buckets
            .get(bucket)
            .and_then(|b| b.get(key))
            .map(|v| v.trim_end_matches('\n').to_owned());
        ready(value)
    }

    fn put(&self, bucket: &str, key: &str, value: &str) -> impl Future<Output = bool> {
        let mut guard = self.inner.lock().expect("lock");
        if guard.fail_put_buckets.contains(bucket) {
            drop(guard);
            return ready(false);
        }
        guard
            .buckets
            .entry(bucket.to_owned())
            .or_default()
            .insert(key.to_owned(), value.to_owned());
        drop(guard);
        ready(true)
    }

    fn list_host_meta_keys(&self) -> impl Future<Output = Vec<String>> {
        let keys = self
            .inner
            .lock()
            .expect("lock")
            .buckets
            .get("deploy_meta")
            .map(|m| m.keys().filter(|k| is_host_meta_key(k)).cloned().collect())
            .unwrap_or_default();
        ready(keys)
    }
}

#[derive(Clone, Debug)]
struct StatusRecord {
    id: u64,
    state: String,
    description: String,
    log_url: Option<String>,
    environment_url: Option<String>,
}

#[derive(Clone, Debug)]
struct CheckRecord {
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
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
    ) -> impl Future<Output = Result<u64, GitHubError>> {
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
    ) -> impl Future<Output = Result<(Option<String>, Option<String>), GitHubError>> {
        let res = self
            .inner
            .lock()
            .expect("lock")
            .statuses
            .get(&deployment_id)
            .and_then(|items| items.iter().max_by_key(|s| s.id))
            .map_or((None, None), |latest| {
                (Some(latest.state.clone()), Some(latest.description.clone()))
            });
        ready(Ok(res))
    }

    fn create_deployment_status(
        &self,
        _repo: &str,
        deployment_id: u64,
        req: CreateDeploymentStatus<'_>,
    ) -> impl Future<Output = Result<Value, GitHubError>> {
        let mut guard = self.inner.lock().expect("lock");
        let last_state = guard
            .statuses
            .get(&deployment_id)
            .and_then(|items| items.iter().max_by_key(|s| s.id))
            .map(|s| s.state.clone());
        if guard.reject_inactive_transition
            && last_state.as_deref() == Some("inactive")
            && matches!(req.state, "in_progress" | "success" | "failure")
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
                state: req.state.to_owned(),
                description: desc.clone(),
                log_url: req.log_url.map(str::to_owned),
                environment_url: req.environment_url.map(str::to_owned),
            });
        guard.call_count += 1;
        drop(guard);
        ready(Ok(
            json!({ "id": status_id, "state": req.state, "description": desc }),
        ))
    }

    fn create_check_run(
        &self,
        _repo: &str,
        req: CreateCheckRun<'_>,
    ) -> impl Future<Output = Result<u64, GitHubError>> {
        let mut guard = self.inner.lock().expect("lock");
        let check_id = guard.next_check_id;
        guard.next_check_id += 1;
        guard.check_runs.insert(
            check_id,
            CheckRecord {
                name: req.name.to_owned(),
                head_sha: req.head_sha.to_owned(),
                status: req.status.to_owned(),
                conclusion: req.conclusion.map(str::to_owned),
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
    ) -> impl Future<Output = Result<Value, GitHubError>> {
        let mut guard = self.inner.lock().expect("lock");
        let record = guard
            .check_runs
            .get_mut(&check_run_id)
            .expect("check run exists");
        if let Some(status) = req.status {
            status.clone_into(&mut record.status);
        }
        if let Some(conclusion) = req.conclusion {
            record.conclusion = Some(conclusion.to_owned());
        }
        if let Some(details_url) = req.details_url {
            record.details_url = Some(details_url.to_owned());
        }
        if let Some(output) = req.output {
            record.output = Some(output);
        }
        guard.call_count += 1;
        drop(guard);
        ready(Ok(json!({ "id": check_run_id })))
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
    fn fetch_json(&self, url: &str) -> impl Future<Output = Result<Value, NotifyError>> {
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

const fn noop_log(_: &str) {}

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
            state: "queued",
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
                status: "queued",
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
    assert!(put_json(nats, "deploy_meta", &format!("dep_{dep_id}"), &meta).await);
    assert!(put_json(nats, "deploy_meta", &format!("host_{host}"), &meta).await);
    assert!(
        nats.put("configs", host, &format!("{store_path} {dep_id} 901\n"))
            .await
    );
    (dep_id, check_id, store_path)
}

#[test]
fn test_detect_runlog_uuid() {
    let tmp = TempDir::new().expect("tempdir");
    let link_uuid = tmp.path().join("fd-uuid");
    std::os::unix::fs::symlink(
        format!("/var/lib/hydra/runcommand-logs/12/{SAMPLE_UUID}"),
        &link_uuid,
    )
    .expect("symlink");
    assert_eq!(detect_runlog_uuid(&link_uuid).as_deref(), Some(SAMPLE_UUID));

    let link_pts = tmp.path().join("fd-pts");
    std::os::unix::fs::symlink("/dev/pts/0", &link_pts).expect("symlink");
    assert_eq!(detect_runlog_uuid(&link_pts), None);

    assert_eq!(detect_runlog_uuid(&tmp.path().join("missing")), None);

    assert_eq!(
        build_runlog_url(HYDRA_URL, 900, Some(SAMPLE_UUID)),
        format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}")
    );
    assert_eq!(
        build_runlog_url(HYDRA_URL, 900, None),
        format!("{HYDRA_URL}/build/900#tabs-runcommandlogs")
    );
}

#[test]
fn test_truncation_and_ansi_stripping() {
    let desc = truncate_description(&"word ".repeat(80), 140);
    assert!(desc.chars().count() <= 140);
    assert!(desc.ends_with("..."));

    assert_eq!(
        strip_ansi("\x1b[32mhello\x1b[0m \x1b[1;31mworld\x1b[0m"),
        "hello world"
    );
    assert_eq!(
        strip_ansi("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
        "link"
    );
    assert_eq!(
        safe_http_url(Some("https://hydra.ts.rasor.us/build/1")),
        Some("https://hydra.ts.rasor.us/build/1")
    );
    assert_eq!(safe_http_url(Some("javascript:alert(1)")), None);
    assert_eq!(safe_http_url(Some("https://")), None);

    let meta = DeployMeta {
        host: Some("azalea".to_owned()),
        store_path: Some("/nix/store/aaaaaaaa11111111-nixos-system-azalea".to_owned()),
        log_url: Some(format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}")),
        environment_url: Some(format!("{HYDRA_URL}/build/901")),
        ..Default::default()
    };
    let log_data = DeployLog {
        phase: Some("succeeded".to_owned()),
        started_at: Some(1000),
        finished_at: Some(1017),
        diff: Some(format!(
            "\x1b[32m[U+]\x1b[0m ```breakout```\n{}",
            "pkg-a 1 -> 2\n".repeat(6000)
        )),
        log: Some(format!(
            "\x1b[31mSENSITIVE_JOURNAL_LINE\x1b[0m {}",
            "activating unit...\n".repeat(5000)
        )),
        ..Default::default()
    };
    let switch_log_url = format!("{DEPLOY_LOGS_URL}/azalea/100");
    let output = format_check_output(
        &meta,
        "success",
        Some(&log_data),
        false,
        Some(&switch_log_url),
    );
    let text = output.text.expect("text present");
    assert!(!text.contains("\x1b["));
    assert!(!text.contains("SENSITIVE_JOURNAL_LINE"));
    assert!(!text.contains("Deploy switch log"));
    assert!(!text.contains("activating unit"));
    assert!(text.chars().count() <= 65_535);
    assert!(output.title.contains("17s"));
    assert!(output.summary.contains(meta.log_url.as_deref().unwrap()));
    assert!(
        output
            .summary
            .contains(meta.environment_url.as_deref().unwrap())
    );
    assert!(output.summary.contains(&switch_log_url));
    assert!(text.contains(&switch_log_url));

    let fenced_output = format_check_output(
        &meta,
        "success",
        Some(&DeployLog {
            phase: Some("succeeded".to_owned()),
            started_at: Some(1000),
            finished_at: Some(1002),
            diff: Some("line 1\n```\nline 2".to_owned()),
            log: Some("SECRET_LOG_DATA".to_owned()),
            ..Default::default()
        }),
        false,
        Some(&switch_log_url),
    );
    let fenced_text = fenced_output.text.expect("fenced text present");
    assert!(fenced_text.contains("````text\nline 1\n```\nline 2\n````"));
    assert!(!fenced_text.contains("SECRET_LOG_DATA"));
}

#[derive(Clone)]
struct RotatingTokenSource {
    calls: Arc<AtomicUsize>,
    seen_force: Arc<AtomicBool>,
}

impl TokenSource for RotatingTokenSource {
    fn get_token(&self, force_refresh: bool) -> impl Future<Output = Result<String, GitHubError>> {
        if force_refresh {
            self.seen_force.store(true, Ordering::SeqCst);
        }
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        ready(Ok(if n == 0 {
            "expired-token".to_owned()
        } else {
            "fresh-token".to_owned()
        }))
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

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let seen_force = Arc::new(AtomicBool::new(false));
    let provider = RotatingTokenSource {
        calls: Arc::new(AtomicUsize::new(0)),
        seen_force: Arc::clone(&seen_force),
    };
    let client = GitHubClient::new(provider, &format!("http://{addr}"))
        .expect("client")
        .with_backoff([Duration::ZERO, Duration::ZERO]);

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
async fn test_notify_creates_deployments_carbon_last_and_skips_unchanged() {
    let tmp = TempDir::new().expect("tempdir");
    let hydra_json = make_hydra_json(tmp.path());
    let nats = FakeNatsKV::new();
    assert!(
        nats.put(
            "configs",
            "azalea",
            "/nix/store/old00000-nixos-system-azalea 50 500\n"
        )
        .await
    );
    let gh = FakeGitHubClient::new(false);
    let cfg = NotifyConfig {
        hydra_json_path: hydra_json,
        hydra_api: HYDRA_API.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        repo: REPO.to_owned(),
        verify_signature: false,
        allowed_signers: None,
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
        clone_url: None,
    };
    let fetcher = MapFetcher::new(SHA_A, None);

    let rc = run_notify(
        &cfg,
        &nats,
        &gh,
        &fetcher,
        &GitCommitVerifier,
        &|| 1000.0,
        &noop_log,
        &noop_log,
    )
    .await
    .expect("run_notify");
    assert_eq!(rc, 0);
    assert!(nats.is_ensured());
    assert_eq!(gh.created_envs(), vec!["azalea", "carbon"]);

    assert_eq!(
        nats.get("configs", "azalea").await.as_deref(),
        Some("/nix/store/aaaaaaaa11111111-nixos-system-azalea 100 901")
    );
    assert_eq!(
        nats.get("configs", "carbon").await.as_deref(),
        Some("/nix/store/cccccccc11111111-nixos-system-carbon 101 902")
    );

    let st = gh.last_status(100);
    assert_eq!(st.state, "queued");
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
    assert_eq!(check.status, "queued");
    assert_eq!(check.head_sha, SHA_A);

    let call_count = gh.call_count();
    let rc2 = run_notify(
        &cfg,
        &nats,
        &gh,
        &fetcher,
        &GitCommitVerifier,
        &|| 1010.0,
        &noop_log,
        &noop_log,
    )
    .await
    .expect("run_notify second");
    assert_eq!(rc2, 0);
    assert_eq!(gh.call_count(), call_count);
}

async fn seed_host_in_state(nats: &FakeNatsKV, gh: &FakeGitHubClient, host: &str, state: &str) {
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
                status: if state == "queued" {
                    "queued"
                } else {
                    "in_progress"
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
        check_run_completed: matches!(state, "success" | "failure" | "inactive"),
        log_url: Some(format!("{HYDRA_URL}/build/100/runcommandlog/{SAMPLE_UUID}")),
        environment_url: Some(format!("{HYDRA_URL}/build/101")),
        ..Default::default()
    };
    assert!(put_json(nats, "deploy_meta", &format!("dep_{dep_id}"), &meta).await);
    assert!(put_json(nats, "deploy_meta", &format!("host_{host}"), &meta).await);
    assert!(
        nats.put(
            "configs",
            host,
            &format!("/nix/store/old-{host} {dep_id} 101\n")
        )
        .await
    );
}

#[tokio::test]
async fn test_notify_supersedes_only_queued_previous_deployments() {
    let tmp = TempDir::new().expect("tempdir");
    let hydra_json = make_hydra_json(tmp.path());
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);

    let states = [
        ("azalea", "queued"),
        ("dahlia", "in_progress"),
        ("nephele", "success"),
        ("sakura", "failure"),
        ("carbon", "inactive"),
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
        verify_signature: false,
        allowed_signers: None,
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
        clone_url: None,
    };
    let rc = run_notify(
        &cfg,
        &nats,
        &gh,
        &MapFetcher::new(SHA_B, Some(Value::Array(new_builds))),
        &GitCommitVerifier,
        &|| 2000.0,
        &noop_log,
        &noop_log,
    )
    .await
    .expect("run_notify");
    assert_eq!(rc, 0);

    let azalea_last = gh.last_status(100);
    assert_eq!(azalea_last.state, "inactive");
    assert!(azalea_last.description.contains(&SHA_B[..8]));
    assert_eq!(gh.check_run(500).conclusion.as_deref(), Some("skipped"));

    for (dep_id, expected_last) in [
        (101, "in_progress"),
        (102, "success"),
        (103, "failure"),
        (104, "inactive"),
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
        verify_signature: true,
        allowed_signers: Some(allowed),
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
        clone_url: Some(origin_s.to_owned()),
    };

    let rc_ok = run_notify(
        &cfg,
        &FakeNatsKV::new(),
        &FakeGitHubClient::new(false),
        &MapFetcher::new(&good_sha, None),
        &GitCommitVerifier,
        &|| 1000.0,
        &noop_log,
        &noop_log,
    )
    .await
    .expect("run_notify good");
    assert_eq!(rc_ok, 0);

    let rc_bad = run_notify(
        &cfg,
        &FakeNatsKV::new(),
        &FakeGitHubClient::new(false),
        &MapFetcher::new(&bad_sha, None),
        &GitCommitVerifier,
        &|| 1000.0,
        &noop_log,
        &noop_log,
    )
    .await
    .expect("run_notify bad");
    assert_eq!(rc_bad, 1);
}

#[tokio::test]
async fn test_notify_nats_publish_failure_marks_error_and_check_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let hydra_json = make_hydra_json(tmp.path());
    let nats = FakeNatsKV::new();
    nats.set_fail_put_bucket("configs");
    let gh = FakeGitHubClient::new(false);
    let cfg = NotifyConfig {
        hydra_json_path: hydra_json,
        hydra_api: HYDRA_API.to_owned(),
        hydra_url: HYDRA_URL.to_owned(),
        repo: REPO.to_owned(),
        verify_signature: false,
        allowed_signers: None,
        runlog_uuid_override: Some(SAMPLE_UUID.to_owned()),
        clone_url: None,
    };

    let rc = run_notify(
        &cfg,
        &nats,
        &gh,
        &MapFetcher::new(SHA_A, None),
        &GitCommitVerifier,
        &|| 1000.0,
        &noop_log,
        &noop_log,
    )
    .await
    .expect("run_notify");
    assert_eq!(rc, 1);
    assert_eq!(gh.last_status(100).state, "error");
    assert_eq!(gh.check_run(500).status, "completed");
    assert_eq!(gh.check_run(500).conclusion.as_deref(), Some("failure"));
}

async fn assert_phase_transitions(
    nats: &FakeNatsKV,
    gh: &FakeGitHubClient,
    reported: &mut ReportedMap,
    dep_id: u64,
    check_id: u64,
    store_path: &str,
) {
    let phases = [
        ("waiting_for_peers", "in_progress", "Waiting for peers"),
        ("realising", "in_progress", "Realising closure on carbon"),
        (
            "switching",
            "in_progress",
            "Running nixos-rebuild switch on carbon",
        ),
    ];
    for (phase, raw_state, expected_desc) in phases {
        put_json(
            nats,
            "deploy_logs",
            &format!("carbon_{dep_id}"),
            &DeployLog {
                host: Some("carbon".to_owned()),
                store_path: Some(store_path.to_owned()),
                previous_path: Some("/nix/store/old00000-nixos-system-carbon".to_owned()),
                phase: Some(phase.to_owned()),
                started_at: Some(1000),
                finished_at: None,
                diff: Some(String::new()),
                log: Some(format!("PRIVATE_LOG_{phase}\n")),
            },
        )
        .await;
        let ok = handle_status_line(
            &format!("{raw_state} {store_path} {dep_id} 901"),
            gh,
            nats,
            REPO,
            HYDRA_URL,
            reported,
            Some(DEPLOY_LOGS_URL),
            &|| 1010.0,
            &noop_log,
        )
        .await;
        assert!(ok);
        assert!(gh.last_status(dep_id).description.contains(expected_desc));
        assert_eq!(gh.check_run(check_id).status, "in_progress");
    }
}

#[tokio::test]
async fn test_status_normal_phases_and_failure() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let (dep_id, check_id, store_path) = seed_host(&nats, &gh, "carbon", 1000).await;
    let mut reported = ReportedMap::new();

    handle_status_line(
        &format!("in_progress {store_path} {dep_id} 901"),
        &gh,
        &nats,
        REPO,
        HYDRA_URL,
        &mut reported,
        Some(DEPLOY_LOGS_URL),
        &|| 1005.0,
        &noop_log,
    )
    .await;
    let hydra_runlog = format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}");
    assert_eq!(
        gh.last_status(dep_id).log_url.as_deref(),
        Some(hydra_runlog.as_str())
    );
    assert_eq!(
        gh.check_run(check_id).details_url.as_deref(),
        Some(hydra_runlog.as_str())
    );

    assert_phase_transitions(&nats, &gh, &mut reported, dep_id, check_id, &store_path).await;

    put_json(
        &nats,
        "deploy_logs",
        &format!("carbon_{dep_id}"),
        &DeployLog {
            host: Some("carbon".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old00000-nixos-system-carbon".to_owned()),
            phase: Some("succeeded".to_owned()),
            started_at: Some(1000),
            finished_at: Some(1025),
            diff: Some("[U+] foo 1.0 -> 2.0\n".to_owned()),
            log: Some("SECRET_SWITCH_OUTPUT\n".to_owned()),
        },
    )
    .await;
    handle_status_line(
        &format!("succeeded {store_path} {dep_id} 901"),
        &gh,
        &nats,
        REPO,
        HYDRA_URL,
        &mut reported,
        Some(DEPLOY_LOGS_URL),
        &|| 1025.0,
        &noop_log,
    )
    .await;

    let expected_switch_url = format!("{DEPLOY_LOGS_URL}/carbon/{dep_id}");
    assert_eq!(gh.last_status(dep_id).state, "success");
    assert_eq!(
        gh.last_status(dep_id).log_url.as_deref(),
        Some(expected_switch_url.as_str())
    );
    assert!(gh.last_status(dep_id).description.contains("25s"));
    let check = gh.check_run(check_id);
    assert_eq!(check.status, "completed");
    assert_eq!(check.conclusion.as_deref(), Some("success"));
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

    assert_eq!(
        format_status_description(
            "failure",
            Some("failed_realise"),
            Some("azalea"),
            &store_path,
            None
        ),
        "Failed to realise closure on azalea"
    );
    assert_eq!(
        format_status_description(
            "failure",
            Some("failed_switch"),
            Some("azalea"),
            &store_path,
            None
        ),
        "nixos-rebuild switch failed on azalea"
    );
}

#[tokio::test]
async fn test_timeout_marks_inactive_and_skips_active_hosts() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let (dep_idle, check_idle, _) = seed_host(&nats, &gh, "azalea", 1000).await;
    let (dep_active, check_active, path_active) = seed_host(&nats, &gh, "dahlia", 1000).await;
    assert!(
        nats.put(
            "status",
            "dahlia",
            &format!("in_progress {path_active} {dep_active} 901\n")
        )
        .await
    );

    assert_eq!(
        check_queued_timeouts(&gh, &nats, REPO, 900, None, 1899.0, &noop_log).await,
        0
    );
    assert_eq!(
        check_queued_timeouts(&gh, &nats, REPO, 900, None, 1900.0, &noop_log).await,
        1
    );
    assert_eq!(gh.last_status(dep_idle).state, "inactive");
    assert_eq!(
        gh.check_run(check_idle).conclusion.as_deref(),
        Some("skipped")
    );
    let meta: DeployMeta = get_json(&nats, "deploy_meta", "host_azalea")
        .await
        .expect("meta");
    assert!(meta.timed_out);
    assert!(nats.get("configs", "azalea").await.is_some());

    assert_eq!(gh.last_status(dep_active).state, "queued");
    assert_eq!(gh.check_run(check_active).conclusion, None);
}

#[tokio::test]
async fn test_wakeup_after_timeout_same_deployment_and_new_check_run() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(false);
    let (dep_id, old_check_id, store_path) = seed_host(&nats, &gh, "azalea", 1000).await;
    let mut reported = ReportedMap::new();

    check_queued_timeouts(
        &gh,
        &nats,
        REPO,
        900,
        Some(&mut reported),
        2000.0,
        &noop_log,
    )
    .await;
    assert_eq!(gh.last_status(dep_id).state, "inactive");
    assert_eq!(
        gh.check_run(old_check_id).conclusion.as_deref(),
        Some("skipped")
    );

    put_json(
        &nats,
        "deploy_logs",
        &format!("azalea_{dep_id}"),
        &DeployLog {
            host: Some("azalea".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old-azalea".to_owned()),
            phase: Some("switching".to_owned()),
            started_at: Some(5000),
            finished_at: None,
            diff: Some(String::new()),
            log: Some("switching\n".to_owned()),
        },
    )
    .await;
    handle_status_line(
        &format!("in_progress {store_path} {dep_id} 901"),
        &gh,
        &nats,
        REPO,
        HYDRA_URL,
        &mut reported,
        None,
        &|| 5005.0,
        &noop_log,
    )
    .await;
    assert_eq!(gh.last_status(dep_id).state, "in_progress");
    let new_meta: DeployMeta = get_json(&nats, "deploy_meta", &format!("dep_{dep_id}"))
        .await
        .expect("meta");
    let new_check_id = new_meta.check_run_id.expect("new check id");
    assert_ne!(new_check_id, old_check_id);
    assert_eq!(gh.check_run(new_check_id).status, "in_progress");
    assert!(
        gh.check_run(new_check_id)
            .output
            .expect("output")
            .summary
            .contains("offline timeout")
    );

    put_json(
        &nats,
        "deploy_logs",
        &format!("azalea_{dep_id}"),
        &DeployLog {
            host: Some("azalea".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old-azalea".to_owned()),
            phase: Some("succeeded".to_owned()),
            started_at: Some(5000),
            finished_at: Some(5012),
            diff: Some(String::new()),
            log: Some("ok\n".to_owned()),
        },
    )
    .await;
    handle_status_line(
        &format!("succeeded {store_path} {dep_id} 901"),
        &gh,
        &nats,
        REPO,
        HYDRA_URL,
        &mut reported,
        None,
        &|| 5012.0,
        &noop_log,
    )
    .await;
    assert_eq!(gh.last_status(dep_id).state, "success");
    assert_eq!(gh.check_run(new_check_id).status, "completed");
    assert_eq!(
        gh.check_run(new_check_id).conclusion.as_deref(),
        Some("success")
    );
    assert_eq!(gh.deployment_count(), 1);
}

#[tokio::test]
async fn test_wakeup_after_timeout_422_creates_replacement_deployment() {
    let nats = FakeNatsKV::new();
    let gh = FakeGitHubClient::new(true);
    let (dep_id, _, store_path) = seed_host(&nats, &gh, "azalea", 1000).await;
    let mut reported = ReportedMap::new();

    check_queued_timeouts(
        &gh,
        &nats,
        REPO,
        900,
        Some(&mut reported),
        2000.0,
        &noop_log,
    )
    .await;
    put_json(
        &nats,
        "deploy_logs",
        &format!("azalea_{dep_id}"),
        &DeployLog {
            host: Some("azalea".to_owned()),
            store_path: Some(store_path.clone()),
            previous_path: Some("/nix/store/old-azalea".to_owned()),
            phase: Some("switching".to_owned()),
            started_at: Some(5000),
            finished_at: None,
            diff: Some(String::new()),
            log: Some("switching\n".to_owned()),
        },
    )
    .await;
    handle_status_line(
        &format!("in_progress {store_path} {dep_id} 901"),
        &gh,
        &nats,
        REPO,
        HYDRA_URL,
        &mut reported,
        Some(DEPLOY_LOGS_URL),
        &|| 5005.0,
        &noop_log,
    )
    .await;
    let meta_after: DeployMeta = get_json(&nats, "deploy_meta", &format!("dep_{dep_id}"))
        .await
        .expect("meta");
    let replacement_id = meta_after.active_deployment_id.expect("replacement");
    assert_ne!(replacement_id, dep_id);
    let expected_switch_url = format!("{DEPLOY_LOGS_URL}/azalea/{dep_id}");
    assert_eq!(gh.last_status(replacement_id).state, "in_progress");
    assert_eq!(
        gh.last_status(replacement_id).log_url.as_deref(),
        Some(expected_switch_url.as_str())
    );

    handle_status_line(
        &format!("succeeded {store_path} {dep_id} 901"),
        &gh,
        &nats,
        REPO,
        HYDRA_URL,
        &mut reported,
        Some(DEPLOY_LOGS_URL),
        &|| 5015.0,
        &noop_log,
    )
    .await;
    assert_eq!(gh.last_status(replacement_id).state, "success");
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
    let mut reported = ReportedMap::new();
    let line = format!("succeeded /nix/store/12345678-nixos-system-nephele {dep_id} 777");
    assert!(
        handle_status_line(
            &line,
            &gh,
            &nats,
            REPO,
            HYDRA_URL,
            &mut reported,
            None,
            &|| 1000.0,
            &noop_log
        )
        .await
    );
    assert_eq!(gh.last_status(dep_id).state, "success");
    assert_eq!(
        gh.last_status(dep_id).log_url.as_deref(),
        Some(format!("{HYDRA_URL}/build/777").as_str())
    );

    let calls_before = gh.call_count();
    assert!(
        handle_status_line(
            &line,
            &gh,
            &nats,
            REPO,
            HYDRA_URL,
            &mut reported,
            None,
            &|| 1001.0,
            &noop_log
        )
        .await
    );
    assert_eq!(gh.call_count(), calls_before);
}

async fn setup_log_server() -> (String, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    install_test_crypto();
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
    assert!(put_json(&nats, "deploy_meta", "dep_100", &meta).await);
    assert!(put_json(&nats, "deploy_meta", "host_carbon", &meta).await);
    assert!(
        put_json(
            &nats,
            "deploy_logs",
            "carbon_100",
            &DeployLog {
                host: Some("carbon".to_owned()),
                store_path: Some("/nix/store/cccccccc11111111-nixos-system-carbon".to_owned()),
                previous_path: Some("/nix/store/old00000-nixos-system-carbon".to_owned()),
                phase: Some("succeeded".to_owned()),
                started_at: Some(1000),
                finished_at: Some(1025),
                diff: Some("\x1b[32m[U+]\x1b[0m foo 1.0 -> 2.0\n".to_owned()),
                log: Some("\x1b[31m<script>alert(1)</script>\x1b[0m\nswitch done\n".to_owned()),
            }
        )
        .await
    );
    let (tx, rx) = watch::channel(false);
    let handle = start_log_server("127.0.0.1:0", nats, rx)
        .await
        .expect("start server");
    (format!("http://{}", handle.addr), tx, handle.task)
}

#[test]
fn test_parse_listen_addr_variants() {
    assert_eq!(
        parse_listen_addr("127.0.0.1:0").expect("ipv4"),
        ("127.0.0.1".to_owned(), 0)
    );
    assert_eq!(
        parse_listen_addr("[::1]:8080").expect("ipv6"),
        ("::1".to_owned(), 8080)
    );
    assert_eq!(
        parse_listen_addr("localhost:8080").expect("hostname"),
        ("localhost".to_owned(), 8080)
    );
    assert!(parse_listen_addr("127.0.0.1").is_err());
    assert!(parse_listen_addr("127.0.0.1:70000").is_err());
}

#[tokio::test]
async fn test_log_server_healthz_and_index() {
    let (base, tx, task) = setup_log_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("healthz");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(resp.text().await.expect("body"), "ok\n");

    let resp = client.get(format!("{base}/")).send().await.expect("index");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/html")
    );
    assert!(
        resp.headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("default-src 'none'; style-src 'unsafe-inline'")
    );
    let body = resp.text().await.expect("body");
    assert!(body.contains(r#"href="/carbon/100""#));
    assert!(body.contains("succeeded"));

    let _ = tx.send(true);
    let _ = task.await;
}

#[tokio::test]
async fn test_log_server_html_and_raw_deploy_log() {
    let (base, tx, task) = setup_log_server().await;
    let client = reqwest::Client::new();

    let resp = client
        .get(format!("{base}/carbon/100"))
        .send()
        .await
        .expect("html");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/html")
    );
    assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert!(
        resp.headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("default-src 'none'; style-src 'unsafe-inline'")
    );
    let body = resp.text().await.expect("body");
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
    );
    assert!(escaped.contains("a &#38; b &#60; c &#62; d &#34;e&#34; &#39;f&#39;"));
    assert!(escaped.contains(r#"href="https://hydra.ts.rasor.us/build/902?a=1&#38;b=2""#));
    assert!(!escaped.contains("javascript:"));

    for raw_path in [
        "/carbon/100.txt",
        "/carbon/100?raw=1",
        "/carbon/100?raw=1&other=2",
    ] {
        let resp = client
            .get(format!("{base}{raw_path}"))
            .send()
            .await
            .expect("raw");
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/plain")
        );
        let body = resp.text().await.expect("body");
        assert!(!body.contains("\x1b["));
        assert!(body.contains("foo 1.0 -> 2.0"));
        assert!(body.contains("<script>alert(1)</script>"));
        assert!(body.contains("switch done"));
    }

    let _ = tx.send(true);
    let _ = task.await;
}

#[tokio::test]
async fn test_log_server_not_found_and_method_not_allowed() {
    let (base, tx, task) = setup_log_server().await;
    let client = reqwest::Client::new();

    for bad_path in [
        "/carbon/999",
        "/../etc/passwd",
        "/carbon/abc",
        "/a/b/c",
        "/carbon//100",
        "//carbon/100",
    ] {
        let addr = base.trim_start_matches("http://");
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let req = format!("GET {bad_path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        let resp_text = String::from_utf8_lossy(&buf);
        let status_line = resp_text.lines().next().unwrap_or("");
        assert!(
            status_line.contains(" 404 "),
            "expected 404 for {bad_path}, got: {status_line}"
        );
    }

    for method in [
        reqwest::Method::POST,
        reqwest::Method::PUT,
        reqwest::Method::DELETE,
        reqwest::Method::PATCH,
    ] {
        let resp = client
            .request(method.clone(), format!("{base}/carbon/100"))
            .send()
            .await
            .expect("method");
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method}");
    }

    let _ = tx.send(true);
    let _ = task.await;
}
