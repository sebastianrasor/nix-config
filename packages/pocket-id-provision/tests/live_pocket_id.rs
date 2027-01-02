use std::env;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fs_err as fs;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use ureq::Agent;
use ureq::http::StatusCode;
use url::Url;

const API_KEY: &str = "test-static-api-key-0123456789abcdef";
const ENC_KEY: &str = "test-encryption-key-0123456789abcdef";
const USER_ID: &str = "8b3c4d9e-5a12-4f6b-9c01-2d3e4f5a6b7c";
const BIN_PATH: &str = env!("CARGO_BIN_EXE_pocket-id-provision");

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct LiveEnv {
    pocket_id_bin: String,
    base_url: Url,
    config_path: std::path::PathBuf,
    state_path: std::path::PathBuf,
    creds_dir: std::path::PathBuf,
    root: std::path::PathBuf,
    child_env: Vec<(&'static str, String)>,
    agent: Agent,
}

fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

fn wait_healthz(agent: &Agent, base_url: &Url) {
    let url = base_url.join("healthz").expect("healthz url");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if matches!(
            agent.get(url.as_str()).call(),
            Ok(resp) if matches!(resp.status(), StatusCode::OK | StatusCode::NO_CONTENT)
        ) {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("pocket-id /healthz did not become ready in time");
}

fn api_get<T: DeserializeOwned>(env: &LiveEnv, path: &str) -> T {
    let url = env.base_url.join(path).expect("api url");
    let mut resp = env
        .agent
        .get(url.as_str())
        .header("X-API-Key", API_KEY)
        .call()
        .expect("GET request");
    assert!(
        resp.status().is_success(),
        "GET {url} returned {}",
        resp.status()
    );
    resp.body_mut().read_json::<T>().expect("decode json")
}

fn run_cli(env: &LiveEnv) {
    let output = Command::new(BIN_PATH)
        .args(["--base-url", env.base_url.as_str(), "--config"])
        .arg(&env.config_path)
        .arg("--state-file")
        .arg(&env.state_path)
        .env("CREDENTIALS_DIRECTORY", &env.creds_dir)
        .output()
        .expect("run pocket-id-provision");
    assert!(
        output.status.success(),
        "pocket-id-provision failed ({}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn sample_config() -> Value {
    json!({
        "users": [{
            "id": USER_ID,
            "username": "sebastian",
            "email": "print@rasor.us",
            "emailVerified": true,
            "firstName": "Sebastian",
            "lastName": "Rasor",
            "displayName": "Sebastian Rasor",
            "isAdmin": true,
            "disabled": false
        }],
        "groups": [{
            "name": "hydra-admins",
            "friendlyName": "Hydra Admins",
            "notes": "",
            "memberUserIds": [USER_ID]
        }],
        "clients": [
            {
                "id": "paperless",
                "name": "Paperless-ngx",
                "notes": "",
                "callbackURLs": ["https://paperless.ts.rasor.us/accounts/oidc/pocket-id/login/callback/"],
                "logoutCallbackURLs": ["https://paperless.ts.rasor.us/"],
                "launchURL": "https://paperless.ts.rasor.us",
                "pkceEnabled": true,
                "requiresReauthentication": false,
                "skipConsent": false,
                "auth": { "kind": "confidential", "secretCredential": "clientSecret-paperless" },
                "access": { "mode": "allUsers" }
            },
            {
                "id": "hydra",
                "name": "Hydra",
                "notes": "",
                "callbackURLs": ["https://hydra.ts.rasor.us/oidc-callback/pocket-id"],
                "logoutCallbackURLs": ["https://hydra.ts.rasor.us/"],
                "launchURL": "https://hydra.ts.rasor.us",
                "pkceEnabled": false,
                "requiresReauthentication": false,
                "skipConsent": false,
                "auth": { "kind": "confidential", "secretCredential": "clientSecret-hydra" },
                "access": { "mode": "restricted", "groups": ["hydra-admins"] }
            }
        ]
    })
}

fn setup_env(root: &Path) -> (LiveEnv, ChildGuard) {
    let pocket_id_bin = env::var("POCKET_ID_BIN").expect("POCKET_ID_BIN must be set");
    let data_dir = root.join("data");
    let uploads_dir = root.join("uploads");
    let cache_dir = root.join("cache");
    let creds_dir = root.join("creds");
    for dir in [&data_dir, &uploads_dir, &cache_dir, &creds_dir] {
        fs::create_dir_all(dir).expect("mkdir");
    }

    let port = free_port();
    let mut cluster_port = free_port();
    while cluster_port == port {
        cluster_port = free_port();
    }
    let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).expect("base url");

    fs::write(creds_dir.join("staticApiKey"), API_KEY).expect("write api key");
    fs::write(
        creds_dir.join("clientSecret-paperless"),
        "paperless-secret-initial-0123456789",
    )
    .expect("write paperless secret");
    fs::write(
        creds_dir.join("clientSecret-hydra"),
        "hydra-secret-initial-0123456789abcd",
    )
    .expect("write hydra secret");

    let child_env = vec![
        ("HOST", "127.0.0.1".to_owned()),
        ("PORT", port.to_string()),
        ("CLUSTER_ADDRESS", "127.0.0.1".to_owned()),
        ("CLUSTER_PORT", cluster_port.to_string()),
        ("APP_URL", "https://id.rasor.app".to_owned()),
        ("ENCRYPTION_KEY", ENC_KEY.to_owned()),
        ("STATIC_API_KEY", API_KEY.to_owned()),
        ("DB_CONNECTION_STRING", data_dir.display().to_string()),
        ("UPLOAD_PATH", uploads_dir.display().to_string()),
        ("CACHE_PATH", cache_dir.display().to_string()),
        ("UI_CONFIG_DISABLED", "true".to_owned()),
        ("ANALYTICS_DISABLED", "true".to_owned()),
        ("VERSION_CHECK_DISABLED", "true".to_owned()),
        ("AUTO_CREATE_CLIENT_SECRET", "false".to_owned()),
        ("DISABLE_RATE_LIMITING", "true".to_owned()),
        ("EMAILS_VERIFIED", "true".to_owned()),
        ("ALLOW_USER_SIGNUPS", "disabled".to_owned()),
        ("FIDO_MDS_URL", "disabled".to_owned()),
        ("FIDO_CMDS_URL", "disabled".to_owned()),
        ("ICON_LIBRARY_URL", "disabled".to_owned()),
        ("GEOLITE_DB_URL", String::new()),
    ];

    let child = Command::new(&pocket_id_bin)
        .current_dir(root)
        .envs(child_env.iter().map(|(k, v)| (*k, v.as_str())))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pocket-id");
    let guard = ChildGuard(child);

    let agent = Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    wait_healthz(&agent, &base_url);

    let live = LiveEnv {
        pocket_id_bin,
        base_url,
        config_path: root.join("config.json"),
        state_path: data_dir.join("provision-state.json"),
        creds_dir,
        root: root.to_path_buf(),
        child_env,
        agent,
    };
    (live, guard)
}

fn secret_ids(env: &LiveEnv, client_id: &str) -> Vec<String> {
    let secrets: Vec<Value> = api_get(env, &format!("api/admin/clients/{client_id}/secrets"));
    assert!(secrets.iter().all(|s| s["isActive"] == true));
    secrets
        .into_iter()
        .map(|s| s["id"].as_str().expect("secret id").to_owned())
        .collect()
}

fn assert_initial_state(env: &LiveEnv) -> (String, String) {
    let mode = fs::metadata(&env.state_path)
        .expect("state metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let user: Value = api_get(env, &format!("api/admin/users/{USER_ID}"));
    assert_eq!(user["username"], "sebastian");
    assert_eq!(user["email"], "print@rasor.us");
    assert_eq!(user["emailVerified"], true);
    assert_eq!(user["isAdmin"], true);

    let groups: Value = api_get(env, "api/admin/user-groups");
    let group_id = groups["data"]
        .as_array()
        .expect("groups array")
        .iter()
        .find(|g| g["name"] == "hydra-admins")
        .expect("hydra-admins exists")["id"]
        .as_str()
        .expect("group id string")
        .to_owned();
    let group_detail: Value = api_get(env, &format!("api/admin/user-groups/{group_id}"));
    assert_eq!(group_detail["users"][0]["id"], USER_ID);

    let p_client: Value = api_get(env, "api/admin/clients/paperless");
    let h_client: Value = api_get(env, "api/admin/clients/hydra");
    assert_eq!(p_client["pkceEnabled"], true);
    assert_eq!(h_client["pkceEnabled"], false);
    assert_eq!(h_client["isGroupRestricted"], true);
    assert_eq!(h_client["allowedUserGroups"][0]["id"], group_id);

    let setup_resp = env
        .agent
        .get(
            env.base_url
                .join("api/signup/setup")
                .expect("setup url")
                .as_str(),
        )
        .call()
        .expect("GET /api/signup/setup");
    assert!(!setup_resp.status().is_success());

    let p_ids = secret_ids(env, "paperless");
    let h_ids = secret_ids(env, "hydra");
    assert_eq!(p_ids.len(), 1);
    assert_eq!(h_ids.len(), 1);
    (p_ids[0].clone(), h_ids[0].clone())
}

fn assert_hot_export(env: &LiveEnv) {
    let export_path = env.root.join("export.zip");
    let status = Command::new(&env.pocket_id_bin)
        .args(["export", "--path"])
        .arg(&export_path)
        .current_dir(&env.root)
        .envs(env.child_env.iter().map(|(k, v)| (*k, v.as_str())))
        .status()
        .expect("run pocket-id export");
    assert!(status.success());

    let listing = Command::new("unzip")
        .arg("-Z1")
        .arg(&export_path)
        .output()
        .expect("run unzip -Z1");
    assert!(listing.status.success());
    let entries = String::from_utf8_lossy(&listing.stdout);
    assert!(
        entries.lines().any(|line| line == "database.json"),
        "{entries}"
    );
    assert!(
        entries.lines().any(|line| line == "francis.bin"),
        "{entries}"
    );
}

#[test]
#[ignore = "requires POCKET_ID_BIN pointing to pocket-id binary"]
fn live_provision_idempotency_rotation_and_export() {
    let tmp = TempDir::new().expect("tempdir");
    let (env, _guard) = setup_env(tmp.path());

    let mut config = sample_config();
    fs::write(&env.config_path, config.to_string()).expect("write config");

    // Pass 1: initial provisioning via the compiled binary.
    run_cli(&env);
    let (p_initial, h_initial) = assert_initial_state(&env);

    // Pass 2: unchanged state leaves secret IDs untouched.
    run_cli(&env);
    assert_eq!(secret_ids(&env, "paperless"), vec![p_initial.clone()]);
    assert_eq!(secret_ids(&env, "hydra"), vec![h_initial.clone()]);

    // Pass 3: rotate paperless secret and update hydra callbackURLs.
    fs::write(
        env.creds_dir.join("clientSecret-paperless"),
        "paperless-secret-rotated-9876543210",
    )
    .expect("rotate paperless secret");
    let updated_callbacks = json!([
        "https://hydra.ts.rasor.us/oidc-callback/pocket-id",
        "https://hydra.ts.rasor.us/oidc-callback/alt"
    ]);
    config["clients"][1]["callbackURLs"] = updated_callbacks.clone();
    fs::write(&env.config_path, config.to_string()).expect("write updated config");
    run_cli(&env);

    let p_rotated = secret_ids(&env, "paperless");
    assert_eq!(p_rotated.len(), 1);
    assert_ne!(p_rotated[0], p_initial);
    assert_eq!(secret_ids(&env, "hydra"), vec![h_initial]);
    let h_client: Value = api_get(&env, "api/admin/clients/hydra");
    assert_eq!(h_client["callbackURLs"], updated_callbacks);

    assert_hot_export(&env);
}
