use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Cursor, ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use github_app_token::{
    AppConfig, CommonArgs, CredentialAction, EnvVars, RunContext, current_epoch_secs,
    default_cache_path, get_token, make_jwt, resolve_config, run_git_credential, run_token,
};
use jiff::Timestamp;
use serde_json::json;
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct RecordedRequest {
    request_line: String,
    headers: HashMap<String, String>,
    body: String,
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop_flag: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(bodies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("listener addr");
        let queue = Arc::new(Mutex::new(VecDeque::from(bodies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (q, reqs, stop) = (
            Arc::clone(&queue),
            Arc::clone(&requests),
            Arc::clone(&stop_flag),
        );

        let handle = thread::spawn(move || {
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).expect("blocking stream");
                        reqs.lock()
                            .expect("requests lock")
                            .push(read_http_request(&mut stream));
                        let body = q
                            .lock()
                            .expect("queue lock")
                            .pop_front()
                            .unwrap_or_else(|| "{}".to_owned());
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            stop_flag,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut impl Read) -> RecordedRequest {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).expect("request line");
    let request_line = request_line.trim_end_matches(['\r', '\n']).to_owned();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("header line");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().expect("content-length");
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).expect("request body");
    }
    RecordedRequest {
        request_line,
        headers,
        body: String::from_utf8(body).expect("utf-8 body"),
    }
}

fn run_openssl(label: &str, configure: impl FnOnce(&mut Command)) {
    let mut cmd = Command::new("openssl");
    configure(&mut cmd);
    let output = cmd.output().expect(label);
    assert!(
        output.status.success(),
        "{label} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn create_keypair(
    dir: &Path,
    name: &str,
    expected_header: &str,
    pkcs1: bool,
) -> (PathBuf, PathBuf) {
    let priv_path = dir.join(format!("private-{name}.pem"));
    let pub_path = dir.join(format!("public-{name}.pem"));
    run_openssl("openssl keygen", |cmd| {
        if pkcs1 {
            cmd.args(["genrsa", "-traditional", "-out"])
                .arg(&priv_path)
                .arg("2048");
        } else {
            cmd.args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
                "-out",
            ])
            .arg(&priv_path);
        }
    });
    let pem_text = fs::read_to_string(&priv_path).expect("read private key");
    assert!(
        pem_text.starts_with(expected_header),
        "expected {expected_header}, got: {}",
        pem_text.lines().next().unwrap_or_default()
    );
    run_openssl("openssl rsa -pubout", |cmd| {
        cmd.args(["rsa", "-in"])
            .arg(&priv_path)
            .args(["-pubout", "-out"])
            .arg(&pub_path);
    });
    (priv_path, pub_path)
}

fn populate_config_dir(dir: &Path, priv_key: &Path) -> PathBuf {
    let cfg_dir = dir.join("cfg");
    fs::create_dir(&cfg_dir).expect("create cfg dir");
    fs::write(cfg_dir.join("app-id"), "12345\n").expect("write app-id");
    fs::write(cfg_dir.join("installation-id"), "67890\n").expect("write installation-id");
    fs::copy(priv_key, cfg_dir.join("private-key.pem")).expect("copy private key");
    cfg_dir
}

fn file_mode(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o777
}

fn verify_jwt_with_openssl(jwt: &str, pub_path: &Path, work_dir: &Path) {
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3, "JWT must have 3 segments");

    let decode_json = |seg: &str| -> serde_json::Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(seg).expect("decode segment"))
            .expect("parse json")
    };
    assert_eq!(decode_json(parts[0]), json!({"alg": "RS256", "typ": "JWT"}));
    assert_eq!(
        decode_json(parts[1]),
        json!({"iat": 1_699_999_940, "exp": 1_700_000_540, "iss": "12345"})
    );

    let sig_path = work_dir.join("sig.bin");
    fs::write(
        &sig_path,
        URL_SAFE_NO_PAD.decode(parts[2]).expect("decode signature"),
    )
    .expect("write sig.bin");

    let mut child = Command::new("openssl")
        .args(["dgst", "-sha256", "-verify"])
        .arg(pub_path)
        .arg("-signature")
        .arg(&sig_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn openssl verify");

    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("{}.{}", parts[0], parts[1]).as_bytes())
        .expect("write signing input");
    let output = child.wait_with_output().expect("wait openssl");
    assert!(
        output.status.success(),
        "openssl verify failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_make_jwt_verifies_with_openssl() {
    let tmp = TempDir::new().expect("tempdir");

    let (pkcs8_priv, pkcs8_pub) =
        create_keypair(tmp.path(), "pkcs8", "-----BEGIN PRIVATE KEY-----", false);
    let pkcs8_jwt = make_jwt("12345", &pkcs8_priv, 1_700_000_000).expect("sign pkcs8 jwt");
    verify_jwt_with_openssl(&pkcs8_jwt, &pkcs8_pub, tmp.path());

    let (pkcs1_priv, pkcs1_pub) =
        create_keypair(tmp.path(), "pkcs1", "-----BEGIN RSA PRIVATE KEY-----", true);
    let pkcs1_jwt = make_jwt("12345", &pkcs1_priv, 1_700_000_000).expect("sign pkcs1 jwt");
    verify_jwt_with_openssl(&pkcs1_jwt, &pkcs1_pub, tmp.path());
}

#[test]
fn test_token_exchange_caching_permissions_and_refresh() {
    let tmp = TempDir::new().expect("tempdir");
    let (priv_key, _) = create_keypair(tmp.path(), "pkcs8", "-----BEGIN PRIVATE KEY-----", false);
    let cache_path = tmp.path().join("token-cache.json");
    let lock_path = tmp.path().join("token-cache.json.lock");

    let base_time = 1_700_000_000i64;
    let first_exp = Timestamp::from_second(base_time + 3600)
        .expect("ts1")
        .to_string();
    let second_exp = Timestamp::from_second(base_time + 7200)
        .expect("ts2")
        .to_string();

    let server = MockServer::start(vec![
        json!({"token": "ghs_first", "expires_at": first_exp}).to_string(),
        json!({"token": "ghs_second", "expires_at": second_exp}).to_string(),
        json!({"token": "ghs_third", "expires_at": second_exp}).to_string(),
        json!({"token": "ghs_forced", "expires_at": second_exp}).to_string(),
    ]);
    let cfg = AppConfig {
        app_id: "12345".to_owned(),
        installation_id: "67890".to_owned(),
        private_key_path: priv_key,
        cache_path: cache_path.clone(),
        api_base: server.base_url.clone(),
    };
    #[expect(clippy::cast_precision_loss)]
    let base_f = base_time as f64;

    // Fresh mint + 0600 permissions on cache and lock files.
    assert_eq!(
        get_token(&cfg, false, base_f).expect("first token"),
        "ghs_first"
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(file_mode(&cache_path), 0o600);
    assert_eq!(file_mode(&lock_path), 0o600);

    // Verify HTTP method, path, headers, and body.
    let req = &server.requests()[0];
    assert_eq!(
        req.request_line,
        "POST /app/installations/67890/access_tokens HTTP/1.1"
    );
    assert_eq!(req.body, "{}");
    for (name, expected) in [
        ("accept", "application/vnd.github+json"),
        ("content-type", "application/json"),
        ("x-github-api-version", "2022-11-28"),
        ("user-agent", "github-app-token"),
    ] {
        assert_eq!(req.headers.get(name).map(String::as_str), Some(expected));
    }
    let jwt = req
        .headers
        .get("authorization")
        .expect("authorization header")
        .strip_prefix("Bearer ")
        .expect("Bearer prefix");
    assert_eq!(jwt.split('.').count(), 3);

    // Cache hit well before safety margin.
    assert_eq!(
        get_token(&cfg, false, base_f + 600.0).expect("cached"),
        "ghs_first"
    );
    assert_eq!(server.requests().len(), 1);

    // Inside 5-minute safety margin -> refreshes.
    assert_eq!(
        get_token(&cfg, false, base_f + 3300.0).expect("refreshed"),
        "ghs_second"
    );
    assert_eq!(server.requests().len(), 2);

    // Corrupt cache file -> recovers and mints fresh token.
    fs::write(&cache_path, "{not-json").expect("corrupt cache");
    assert_eq!(
        get_token(&cfg, false, base_f + 3400.0).expect("recovered"),
        "ghs_third"
    );
    assert_eq!(server.requests().len(), 3);

    // force_refresh -> bypasses valid cache.
    assert_eq!(
        get_token(&cfg, true, base_f + 3400.0).expect("forced"),
        "ghs_forced"
    );
    assert_eq!(server.requests().len(), 4);
}

#[test]
fn test_optional_missing_credentials_exits_zero() {
    let tmp = TempDir::new().expect("tempdir");
    let args = CommonArgs {
        config_dir: Some(tmp.path().to_string_lossy().into_owned()),
        ..CommonArgs::default()
    };
    let env = EnvVars::default();
    let ctx = RunContext {
        env: &env,
        uid: 1000,
        now: 1_700_000_000.0,
    };

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_token(&args, true, false, ctx, &mut out, &mut err),
        ExitCode::SUCCESS
    );
    assert!(out.is_empty() && err.is_empty());

    let (mut out, mut err) = (Vec::new(), Vec::new());
    assert_eq!(
        run_token(&args, false, false, ctx, &mut out, &mut err),
        ExitCode::FAILURE
    );
    assert_eq!(out, b"");
    assert_eq!(
        String::from_utf8(err).expect("utf8"),
        "github-app-token: missing GitHub App credentials (app-id, installation-id, private-key.pem)\n"
    );
}

fn call_git_credential(
    action: CredentialAction,
    args: &CommonArgs,
    ctx: RunContext<'_>,
    stdin: &str,
) -> (ExitCode, String, String) {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let rc = run_git_credential(
        action,
        args,
        ctx,
        Cursor::new(stdin),
        &mut stdout,
        &mut stderr,
    );
    (
        rc,
        String::from_utf8(stdout).expect("utf8 stdout"),
        String::from_utf8(stderr).expect("utf8 stderr"),
    )
}

#[test]
fn test_git_credential_flows() {
    let tmp = TempDir::new().expect("tempdir");
    let empty_dir = tmp.path().join("empty");
    fs::create_dir(&empty_dir).expect("empty dir");
    let cache_path = tmp.path().join("cache.json");
    let env = EnvVars::default();
    let ctx = RunContext {
        env: &env,
        uid: 1000,
        now: current_epoch_secs(),
    };

    // Missing credentials -> silent exit 0.
    let missing_args = CommonArgs {
        config_dir: Some(empty_dir.to_string_lossy().into_owned()),
        ..CommonArgs::default()
    };
    let (rc, out, err) = call_git_credential(
        CredentialAction::Get,
        &missing_args,
        ctx,
        "protocol=https\nhost=github.com\n\n",
    );
    assert_eq!(
        (rc, out.as_str(), err.as_str()),
        (ExitCode::SUCCESS, "", "")
    );

    let (priv_key, _) = create_keypair(tmp.path(), "pkcs8", "-----BEGIN PRIVATE KEY-----", false);
    let cfg_dir = populate_config_dir(tmp.path(), &priv_key);
    let future_exp = Timestamp::from_second(Timestamp::now().as_second() + 3600)
        .expect("future exp")
        .to_string();
    let server = MockServer::start(vec![
        json!({"token": "ghs_git", "expires_at": future_exp}).to_string(),
    ]);
    let args = CommonArgs {
        config_dir: Some(cfg_dir.to_string_lossy().into_owned()),
        cache_file: Some(cache_path.to_string_lossy().into_owned()),
        api_base: Some(server.base_url.clone()),
        ..CommonArgs::default()
    };

    // Non-github host or non-https protocol -> silent exit 0 without calling API.
    for input in [
        "protocol=https\nhost=example.com\n\n",
        "protocol=http\nhost=github.com\n\n",
    ] {
        let (rc, out, err) = call_git_credential(CredentialAction::Get, &args, ctx, input);
        assert_eq!(
            (rc, out.as_str(), err.as_str()),
            (ExitCode::SUCCESS, "", "")
        );
    }
    assert_eq!(server.requests().len(), 0);

    // https://github.com -> returns x-access-token credentials.
    let (rc, out, err) = call_git_credential(
        CredentialAction::Get,
        &args,
        ctx,
        "protocol=https\nhost=github.com\n\n",
    );
    assert_eq!(
        (rc, out.as_str(), err.as_str()),
        (
            ExitCode::SUCCESS,
            "username=x-access-token\npassword=ghs_git\n",
            "",
        )
    );
    assert!(cache_path.exists());
    assert_eq!(server.requests().len(), 1);

    // store -> no-op.
    assert_eq!(
        call_git_credential(CredentialAction::Store, &args, ctx, "").0,
        ExitCode::SUCCESS
    );
    assert!(cache_path.exists());

    // erase -> deletes cache.
    assert_eq!(
        call_git_credential(CredentialAction::Erase, &args, ctx, "").0,
        ExitCode::SUCCESS
    );
    assert!(!cache_path.exists());
}

#[test]
fn test_resolve_config_precedence_and_defaults() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let cfg_dir = home.join(".config/github-app");
    fs::create_dir_all(&cfg_dir).expect("create config dir");
    fs::write(cfg_dir.join("app-id"), "file-app\n").expect("app-id");
    fs::write(cfg_dir.join("installation-id"), "file-inst\n").expect("inst-id");
    fs::write(cfg_dir.join("private-key.pem"), "dummy").expect("key");

    let env = EnvVars {
        github_app_dir: Some("~/.config/github-app".to_owned()),
        github_app_id: Some(String::new()),
        github_app_installation_id: Some("env-inst".to_owned()),
        xdg_runtime_dir: Some(tmp.path().to_string_lossy().into_owned()),
        home: Some(home),
        ..EnvVars::default()
    };

    let cfg = resolve_config(&CommonArgs::default(), &env, 4242).expect("resolved config");
    assert_eq!(cfg.app_id, "file-app");
    assert_eq!(cfg.installation_id, "env-inst");
    assert_eq!(cfg.private_key_path, cfg_dir.join("private-key.pem"));
    assert_eq!(
        cfg.cache_path,
        default_cache_path(
            "file-app",
            "env-inst",
            Some(&tmp.path().to_string_lossy()),
            4242
        )
    );
    assert_eq!(cfg.api_base, "https://api.github.com");

    let cache_name = cfg
        .cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("filename");
    assert!(cache_name.starts_with("github-app-token-4242-"));
    assert_eq!(
        cfg.cache_path.extension().and_then(|e| e.to_str()),
        Some("json")
    );
    // "github-app-token-4242-" (22) + 12 hex + ".json" (5) = 39
    assert_eq!(cache_name.len(), 39);
}
