use std::collections::VecDeque;
use std::fs;
use std::io::{self, Cursor, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use aws_lc_rs::encoding::{AsDer, Pkcs8V1Der, PublicKeyX509Der};
use aws_lc_rs::rsa::{KeySize, PrivateDecryptingKey};
use jiff::Timestamp;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use mockito::Server;
use pem::Pem;
use pkcs8::PrivateKeyInfo;
use serde_json::json;
use tempfile::TempDir;

use super::{
    AppConfig, CachePolicy, Cli, Commands, CommonArgs, CredentialAction, DEFAULT_API_BASE,
    JwtClaims, MISSING_CREDENTIALS_MSG, RunEnv, TokenArgs, default_cache_path, expand_tilde, run,
};

struct TestKeys {
    pkcs8: Vec<u8>,
    pkcs1: Vec<u8>,
    public: Vec<u8>,
}

static KEYS: LazyLock<TestKeys> = LazyLock::new(|| {
    let key = PrivateDecryptingKey::generate(KeySize::Rsa2048).expect("generate RSA key");
    let pkcs8_der = AsDer::<Pkcs8V1Der>::as_der(&key).expect("encode PKCS#8 DER");
    let pkcs8_info =
        PrivateKeyInfo::try_from(pkcs8_der.as_ref()).expect("parse PKCS#8 PrivateKeyInfo");
    let pub_der = AsDer::<PublicKeyX509Der>::as_der(&key.public_key()).expect("encode SPKI DER");
    let to_pem = |tag, bytes: &[u8]| pem::encode(&Pem::new(tag, bytes.to_vec())).into_bytes();
    TestKeys {
        pkcs8: to_pem("PRIVATE KEY", pkcs8_der.as_ref()),
        pkcs1: to_pem("RSA PRIVATE KEY", pkcs8_info.private_key),
        public: to_pem("PUBLIC KEY", pub_der.as_ref()),
    }
});

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(ErrorKind::BrokenPipe, "broken pipe"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn runtime(now: Timestamp) -> RunEnv {
    RunEnv {
        home: None,
        config_home: None,
        runtime_dir: None,
        uid: 1000,
        now,
    }
}

fn write_cfg_files(dir: &Path, app: &str, inst: &str, key: &[u8]) -> PathBuf {
    fs::create_dir_all(dir).expect("create config directory");
    fs::write(dir.join("app-id"), format!("{app}\n")).expect("write app-id");
    fs::write(dir.join("installation-id"), format!("{inst}\n")).expect("write installation-id");
    fs::write(dir.join("private-key.pem"), key).expect("write private-key.pem");
    dir.to_path_buf()
}

fn verify_jwt(jwt: &str) -> JwtClaims {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_exp = false;
    let data = jsonwebtoken::decode::<JwtClaims>(
        jwt,
        &DecodingKey::from_rsa_pem(&KEYS.public).expect("parse test public key"),
        &validation,
    )
    .expect("decode and verify RS256 JWT");
    assert_eq!(data.header.alg, Algorithm::RS256);
    data.claims
}

fn file_mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("read file metadata")
        .permissions()
        .mode()
        & 0o777
}

fn run_tok(args: TokenArgs, rt: &RunEnv, stdout: impl Write) -> (ExitCode, String) {
    let mut err = Vec::new();
    let rc = run(
        &Cli {
            command: Commands::Token(args),
        },
        rt,
        Cursor::new(""),
        stdout,
        &mut err,
    );
    (rc, String::from_utf8(err).expect("utf-8 stderr"))
}

fn run_cred(
    action: CredentialAction,
    common: CommonArgs,
    rt: &RunEnv,
    stdin: &str,
) -> (ExitCode, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let rc = run(
        &Cli {
            command: Commands::GitCredential { common, action },
        },
        rt,
        Cursor::new(stdin),
        &mut out,
        &mut err,
    );
    (
        rc,
        String::from_utf8(out).expect("utf-8 stdout"),
        String::from_utf8(err).expect("utf-8 stderr"),
    )
}

#[test]
fn make_jwt_supports_pkcs8_and_pkcs1() {
    let tmp = TempDir::new().expect("create temp dir");
    let now = Timestamp::from_second(1_700_000_000).expect("construct base timestamp");
    for (name, pem) in [
        ("pkcs8.pem", &KEYS.pkcs8[..]),
        ("pkcs1.pem", &KEYS.pkcs1[..]),
    ] {
        let key_path = tmp.path().join(name);
        fs::write(&key_path, pem).expect("write private key");
        let cfg = AppConfig {
            app_id: "12345".into(),
            installation_id: 67890,
            private_key_path: key_path,
            cache_path: tmp.path().join("unused.json"),
            api_base: DEFAULT_API_BASE.into(),
        };
        assert_eq!(
            verify_jwt(&cfg.make_jwt(now).expect("sign JWT")),
            JwtClaims {
                iat: 1_699_999_940,
                exp: 1_700_000_540,
                iss: "12345".into(),
            }
        );
    }
}

#[test]
#[expect(
    clippy::significant_drop_tightening,
    reason = "keep mockito server alive until requests complete"
)]
fn token_exchange_caching_permissions_and_refresh() {
    let tmp = TempDir::new().expect("create temp dir");
    let key_path = tmp.path().join("pkcs8.pem");
    fs::write(&key_path, &KEYS.pkcs8).expect("write PKCS#8 private key");
    let (cache, lock) = (
        tmp.path().join("token-cache.json"),
        tmp.path().join("token-cache.json.lock"),
    );
    let t0 = Timestamp::from_second(1_700_000_000).expect("construct base timestamp");
    let at =
        |secs| Timestamp::from_second(t0.as_second() + secs).expect("compute offset timestamp");
    let body = |tok, secs| json!({"token": tok, "expires_at": at(secs).to_string()}).to_string();
    let responses = Arc::new(Mutex::new(VecDeque::from([
        body("ghs_1", 3600),
        body("ghs_2", 7200),
        body("ghs_3", 7200),
        body("ghs_4", 7200),
    ])));
    let hits = Arc::new(AtomicUsize::new(0));
    let (q, hit_count) = (Arc::clone(&responses), Arc::clone(&hits));

    let mut server = Server::new();
    let mock = server
        .mock("POST", "/app/installations/67890/access_tokens")
        .match_header("accept", "application/vnd.github+json")
        .match_header("content-type", "application/json; charset=utf-8")
        .match_header("x-github-api-version", "2022-11-28")
        .match_header("user-agent", "github-app-token")
        .match_body("{}")
        .with_header("content-type", "application/json")
        .with_body_from_request(move |req| {
            hit_count.fetch_add(1, Ordering::SeqCst);
            let auth = req.header("authorization")[0]
                .to_str()
                .expect("utf-8 authorization header");
            let jwt = auth.strip_prefix("Bearer ").expect("Bearer JWT prefix");
            assert_eq!(verify_jwt(jwt).iss, "12345");
            q.lock()
                .expect("lock response queue")
                .pop_front()
                .unwrap_or_else(|| "{}".into())
                .into_bytes()
        })
        .expect(4)
        .create();

    let cfg = AppConfig {
        app_id: "12345".into(),
        installation_id: 67890,
        private_key_path: key_path,
        cache_path: cache.clone(),
        api_base: server.url(),
    };
    let tok = |policy, secs| cfg.get_token(policy, at(secs)).expect("fetch token");

    assert_eq!(tok(CachePolicy::UseCache, 0), "ghs_1");
    assert_eq!((file_mode(&cache), file_mode(&lock)), (0o600, 0o600));
    assert_eq!(tok(CachePolicy::UseCache, 600), "ghs_1");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(tok(CachePolicy::UseCache, 3300), "ghs_2");
    fs::write(&cache, "{bad").expect("write corrupt cache");
    assert_eq!(tok(CachePolicy::UseCache, 3400), "ghs_3");
    assert_eq!(tok(CachePolicy::ForceRefresh, 3400), "ghs_4");
    mock.assert();
}

#[test]
fn rejects_non_numeric_installation_id() {
    let tmp = TempDir::new().expect("create temp dir");
    let key = tmp.path().join("k.pem");
    fs::write(&key, "dummy").expect("write dummy key");
    let args = CommonArgs {
        app_id: Some("12345".into()),
        installation_id: Some("../evil".into()),
        private_key: Some(key),
        ..CommonArgs::default()
    };
    let err = AppConfig::resolve(
        &args,
        &runtime(Timestamp::from_second(1_700_000_000).expect("construct timestamp")),
    )
    .expect_err("non-numeric installation ID must fail");
    assert!(
        format!("{err:#}").contains("invalid installation ID"),
        "unexpected error: {err:#}"
    );
}

#[test]
#[expect(
    clippy::significant_drop_tightening,
    reason = "keep mockito server alive until requests complete"
)]
fn optional_missing_credentials_and_stdout_error() {
    let tmp = TempDir::new().expect("create temp dir");
    let rt = runtime(Timestamp::from_second(1_700_000_000).expect("construct timestamp"));
    let base = CommonArgs {
        config_dir: Some(tmp.path().to_path_buf()),
        ..CommonArgs::default()
    };

    let mut out = Vec::new();
    let (rc, err) = run_tok(
        TokenArgs {
            common: base.clone(),
            optional: true,
            force_refresh: false,
        },
        &rt,
        &mut out,
    );
    assert_eq!(
        (rc, out.as_slice(), err.as_str()),
        (ExitCode::SUCCESS, b"".as_slice(), "")
    );

    let mut out = Vec::new();
    let (rc, err) = run_tok(
        TokenArgs {
            common: base,
            optional: false,
            force_refresh: false,
        },
        &rt,
        &mut out,
    );
    assert_eq!(
        (rc, out.as_slice(), err),
        (
            ExitCode::FAILURE,
            b"".as_slice(),
            format!("github-app-token: {MISSING_CREDENTIALS_MSG}\n"),
        )
    );

    let cfg_dir = write_cfg_files(&tmp.path().join("cfg"), "12345", "67890", &KEYS.pkcs8);
    let exp = Timestamp::from_second(rt.now.as_second() + 3600)
        .expect("compute expiry timestamp")
        .to_string();
    let mut server = Server::new();
    let mock = server
        .mock("POST", "/app/installations/67890/access_tokens")
        .with_header("content-type", "application/json")
        .with_body(json!({"token": "ghs_p", "expires_at": exp}).to_string())
        .expect(1)
        .create();
    let ok = TokenArgs {
        common: CommonArgs {
            config_dir: Some(cfg_dir),
            cache_file: Some(tmp.path().join("pipe.json")),
            api_base: Some(server.url()),
            ..CommonArgs::default()
        },
        optional: false,
        force_refresh: false,
    };
    let (rc, err) = run_tok(ok, &rt, FailingWriter);
    assert_eq!(rc, ExitCode::FAILURE);
    assert!(err.contains("failed to write token"));
    mock.assert();
}

#[test]
#[expect(
    clippy::significant_drop_tightening,
    reason = "keep mockito server alive until requests complete"
)]
fn git_credential_flows() {
    let tmp = TempDir::new().expect("create temp dir");
    let empty = tmp.path().join("empty");
    fs::create_dir(&empty).expect("create empty config directory");
    let cache = tmp.path().join("cache.json");
    let rt = runtime(Timestamp::now());
    let gh = "protocol=https\nhost=github.com\n\n";
    let ok_empty = (ExitCode::SUCCESS, String::new(), String::new());

    assert_eq!(
        run_cred(
            CredentialAction::Get,
            CommonArgs {
                config_dir: Some(empty),
                ..CommonArgs::default()
            },
            &rt,
            gh,
        ),
        ok_empty
    );

    let exp = Timestamp::from_second(rt.now.as_second() + 3600)
        .expect("compute expiry timestamp")
        .to_string();
    let mut server = Server::new();
    let mock = server
        .mock("POST", "/app/installations/67890/access_tokens")
        .with_header("content-type", "application/json")
        .with_body(json!({"token": "ghs_git", "expires_at": exp}).to_string())
        .expect(1)
        .create();
    let args = CommonArgs {
        config_dir: Some(write_cfg_files(
            &tmp.path().join("cfg"),
            "12345",
            "67890",
            &KEYS.pkcs8,
        )),
        cache_file: Some(cache.clone()),
        api_base: Some(server.url()),
        ..CommonArgs::default()
    };
    let cred = |action, stdin| run_cred(action, args.clone(), &rt, stdin);

    for input in [
        "protocol=https\nhost=example.com\n\n",
        "protocol=http\nhost=github.com\n\n",
    ] {
        assert_eq!(cred(CredentialAction::Get, input), ok_empty);
    }
    assert_eq!(
        cred(CredentialAction::Get, gh),
        (
            ExitCode::SUCCESS,
            "username=x-access-token\npassword=ghs_git\n".into(),
            String::new(),
        )
    );
    mock.assert();
    assert!(cache.exists());
    assert_eq!(cred(CredentialAction::Store, "").0, ExitCode::SUCCESS);
    assert!(cache.exists());
    assert_eq!(
        cred(
            CredentialAction::Erase,
            "protocol=https\nhost=example.com\n\n",
        )
        .0,
        ExitCode::SUCCESS
    );
    assert!(cache.exists());
    assert_eq!(cred(CredentialAction::Erase, gh).0, ExitCode::SUCCESS);
    assert!(!cache.exists());
    fs::write(&cache, "{}").expect("recreate cache file");
    assert_eq!(cred(CredentialAction::Erase, "").0, ExitCode::SUCCESS);
    assert!(!cache.exists());
}

#[test]
fn resolve_config_precedence_xdg_tilde_and_no_home() {
    let tmp = TempDir::new().expect("create temp dir");
    let (home, xdg) = (tmp.path().join("home"), tmp.path().join("xdg"));
    let cfg_dir = write_cfg_files(&xdg.join("github-app"), "file-app", "11111", b"dummy");
    let key = cfg_dir.join("private-key.pem");
    let rt = RunEnv {
        home: Some(home.clone()),
        config_home: Some(xdg),
        runtime_dir: Some(tmp.path().to_path_buf()),
        uid: 4242,
        now: Timestamp::from_second(1_700_000_000).expect("construct base timestamp"),
    };

    let cfg = AppConfig::resolve(
        &CommonArgs {
            app_id: Some(String::new()),
            installation_id: Some("67890".into()),
            ..CommonArgs::default()
        },
        &rt,
    )
    .expect("resolve config")
    .expect("some config");
    assert_eq!(cfg.app_id, "file-app");
    assert_eq!(cfg.installation_id, 67890);
    assert_eq!(cfg.private_key_path, key);
    assert_eq!(
        cfg.cache_path,
        default_cache_path("file-app", 67890, Some(tmp.path()), 4242)
    );
    assert_eq!(cfg.api_base, DEFAULT_API_BASE);
    let name = cfg
        .cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("utf-8 cache filename");
    assert!(name.starts_with("github-app-token-4242-"));
    assert!(Path::new(name).extension().is_some_and(|e| e == "json"));
    assert_eq!(name.len(), 39); // "github-app-token-4242-" (22) + 12 hex + ".json" (5)

    assert_eq!(expand_tilde(Path::new("~"), Some(&home)), home);
    assert_eq!(
        expand_tilde(Path::new("~/sub"), Some(&home)),
        home.join("sub")
    );
    assert_eq!(
        expand_tilde(Path::new("~other/sub"), Some(&home)),
        PathBuf::from("~other/sub")
    );
    let tilde_dir = write_cfg_files(
        &home.join(".config/github-app"),
        "tilde-app",
        "22222",
        b"dummy",
    );
    assert_eq!(
        AppConfig::resolve(
            &CommonArgs {
                config_dir: Some(PathBuf::from("~/.config/github-app")),
                ..CommonArgs::default()
            },
            &rt,
        )
        .expect("resolve tilde config")
        .expect("some tilde config")
        .private_key_path,
        tilde_dir.join("private-key.pem")
    );

    let explicit = CommonArgs {
        app_id: Some("explicit-app".into()),
        installation_id: Some("99999".into()),
        private_key: Some(key.clone()),
        cache_file: Some(tmp.path().join("explicit-cache.json")),
        ..CommonArgs::default()
    };
    let no_home = AppConfig::resolve(&explicit, &runtime(rt.now))
        .expect("resolve explicit config without HOME")
        .expect("some explicit config");
    assert_eq!(
        (
            no_home.app_id.as_str(),
            no_home.installation_id,
            no_home.private_key_path.as_path(),
        ),
        ("explicit-app", 99999, key.as_path())
    );
}
