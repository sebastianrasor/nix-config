use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use aws_lc_rs::digest;
use jiff::Timestamp;
use serde_json::json;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_github-app-token");
const MISSING_MSG: &str =
    "github-app-token: missing GitHub App credentials (app-id, installation-id, private-key.pem)\n";

#[test]
fn cli_missing_credentials() {
    let tmp = TempDir::new().expect("create temp dir");
    let opt = Command::new(BIN)
        .env_clear()
        .args(["token", "--optional", "--config-dir"])
        .arg(tmp.path())
        .output()
        .expect("run optional token subcommand");
    assert!(opt.status.success());
    assert_eq!((opt.stdout, opt.stderr), (b"".to_vec(), b"".to_vec()));

    let req = Command::new(BIN)
        .env_clear()
        .args(["token", "--config-dir"])
        .arg(tmp.path())
        .output()
        .expect("run required token subcommand");
    assert!(!req.status.success());
    assert_eq!(req.stdout, b"");
    assert_eq!(
        String::from_utf8(req.stderr).expect("utf-8 stderr"),
        MISSING_MSG
    );
}

#[test]
fn cli_env_precedence() {
    let tmp = TempDir::new().expect("create temp dir");
    // Simulate a 0750 XDG_RUNTIME_DIR (e.g. systemd RuntimeDirectoryMode=0750).
    fs::set_permissions(tmp.path(), Permissions::from_mode(0o750)).expect("chmod 0750 tmp");
    let cfg = tmp.path().join("cfg");
    fs::create_dir(&cfg).expect("create config directory");
    fs::write(cfg.join("app-id"), "file-app\n").expect("write app-id");
    fs::write(cfg.join("installation-id"), "11111\n").expect("write installation-id");
    fs::write(cfg.join("private-key.pem"), "dummy").expect("write private-key.pem");

    let uid = rustix::process::getuid().as_raw();
    let d = digest::digest(&digest::SHA256, b"file-app:99999");
    let cache_dir = tmp.path().join(format!("github-app-token-{uid}"));
    fs::create_dir(&cache_dir).expect("create private cache dir");
    fs::set_permissions(&cache_dir, Permissions::from_mode(0o700)).expect("chmod 0700 cache dir");
    let cache = cache_dir.join(format!(
        "github-app-token-{uid}-{}.json",
        hex::encode(&d.as_ref()[..6])
    ));
    let exp = Timestamp::from_second(Timestamp::now().as_second() + 3600)
        .expect("compute expiry timestamp")
        .to_string();
    fs::write(
        &cache,
        json!({"token": "ghs_cli", "expires_at": exp}).to_string(),
    )
    .expect("write cached token");
    fs::set_permissions(&cache, Permissions::from_mode(0o600)).expect("chmod 0600 cache");

    let out = Command::new(BIN)
        .env_clear()
        .env("GITHUB_APP_DIR", &cfg)
        .env("GITHUB_APP_ID", "")
        .env("GITHUB_APP_INSTALLATION_ID", "99999")
        .env("XDG_RUNTIME_DIR", tmp.path())
        .arg("token")
        .output()
        .expect("run token subcommand with env vars");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).expect("utf-8 stdout"),
        "ghs_cli\n"
    );
}

#[test]
fn cli_empty_path_env_vars_and_flags_treated_as_unset() {
    let tmp = TempDir::new().expect("create temp dir");
    fs::set_permissions(tmp.path(), Permissions::from_mode(0o700)).expect("chmod 0700 tmp");
    let empty_xdg = tmp.path().join("empty-xdg");
    fs::create_dir(&empty_xdg).expect("create empty XDG_CONFIG_HOME");

    let empty_env = Command::new(BIN)
        .env_clear()
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .env("GITHUB_APP_DIR", "")
        .env("GITHUB_APP_PRIVATE_KEY", "")
        .env("GITHUB_APP_TOKEN_CACHE", "")
        .args(["token", "--optional"])
        .output()
        .expect("run optional token with empty path env vars");
    assert!(
        empty_env.status.success(),
        "{}",
        String::from_utf8_lossy(&empty_env.stderr)
    );
    assert_eq!(
        (empty_env.stdout, empty_env.stderr),
        (b"".to_vec(), b"".to_vec())
    );

    let empty_flags = Command::new(BIN)
        .env_clear()
        .env("XDG_CONFIG_HOME", &empty_xdg)
        .args([
            "token",
            "--optional",
            "--config-dir",
            "",
            "--private-key",
            "",
            "--cache-file",
            "",
        ])
        .output()
        .expect("run optional token with empty path flags");
    assert!(
        empty_flags.status.success(),
        "{}",
        String::from_utf8_lossy(&empty_flags.stderr)
    );
    assert_eq!(
        (empty_flags.stdout, empty_flags.stderr),
        (b"".to_vec(), b"".to_vec())
    );

    let cfg = tmp.path().join("cfg");
    fs::create_dir(&cfg).expect("create config directory");
    fs::write(cfg.join("app-id"), "empty-path-app\n").expect("write app-id");
    fs::write(cfg.join("installation-id"), "22222\n").expect("write installation-id");
    fs::write(cfg.join("private-key.pem"), "dummy").expect("write private-key.pem");

    let uid = rustix::process::getuid().as_raw();
    let d = digest::digest(&digest::SHA256, b"empty-path-app:22222");
    let cache_dir = tmp.path().join(format!("github-app-token-{uid}"));
    fs::create_dir(&cache_dir).expect("create private cache dir");
    fs::set_permissions(&cache_dir, Permissions::from_mode(0o700)).expect("chmod 0700 cache dir");
    let cache = cache_dir.join(format!(
        "github-app-token-{uid}-{}.json",
        hex::encode(&d.as_ref()[..6])
    ));
    let exp = Timestamp::from_second(Timestamp::now().as_second() + 3600)
        .expect("compute expiry timestamp")
        .to_string();
    fs::write(
        &cache,
        json!({"token": "ghs_empty_paths", "expires_at": exp}).to_string(),
    )
    .expect("write cached token");
    fs::set_permissions(&cache, Permissions::from_mode(0o600)).expect("chmod 0600 cache");

    let out = Command::new(BIN)
        .env_clear()
        .env("GITHUB_APP_DIR", &cfg)
        .env("GITHUB_APP_PRIVATE_KEY", "")
        .env("GITHUB_APP_TOKEN_CACHE", "")
        .env("XDG_RUNTIME_DIR", tmp.path())
        .arg("token")
        .output()
        .expect("run token with valid dir and empty path overrides");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).expect("utf-8 stdout"),
        "ghs_empty_paths\n"
    );
}
