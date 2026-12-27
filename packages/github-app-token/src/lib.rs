//! Mint and cache short-lived GitHub App installation tokens.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::{Args, ValueEnum};
use jiff::Timestamp;
use ring::digest;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::Builder as TempFileBuilder;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// Tokens within this many seconds of expiry are refreshed proactively.
pub const SAFETY_MARGIN_SECONDS: f64 = 300.0;

/// Default GitHub REST API base URL.
pub const DEFAULT_API_BASE: &str = "https://api.github.com";

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const PRIVATE_FILE_MODE: u32 = 0o600;
const JWT_HEADER_JSON: &[u8] = br#"{"alg":"RS256","typ":"JWT"}"#;
const JWT_IAT_SKEW_SECS: i64 = 60;
const JWT_TTL_SECS: i64 = 540;
const MISSING_CREDENTIALS_MSG: &str =
    "github-app-token: missing GitHub App credentials (app-id, installation-id, private-key.pem)";

/// Structured error returned by token minting, caching, and CLI helpers.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TokenError {
    /// Filesystem or stream I/O failure.
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },

    /// Failed to parse a PEM-encoded private key file.
    #[error("failed to parse PEM private key {}: {source}", path.display())]
    Pem {
        path: PathBuf,
        #[source]
        source: pem::PemError,
    },

    /// PEM label was neither PKCS#8 `PRIVATE KEY` nor PKCS#1 `RSA PRIVATE KEY`.
    #[error("unsupported PEM tag {tag:?} in {}", path.display())]
    UnsupportedPemTag { path: PathBuf, tag: String },

    /// DER key material could not be parsed as an RSA private key.
    #[error("invalid RSA private key {}: {detail}", path.display())]
    InvalidPrivateKey { path: PathBuf, detail: String },

    /// RSA signing failed.
    #[error("failed to sign JWT: {0}")]
    Signing(String),

    /// JSON serialization or deserialization failed.
    #[error("{context}: {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },

    /// HTTP request failed.
    #[error("HTTP request failed: {0}")]
    Http(#[source] Box<ureq::Error>),

    /// GitHub API returned a JSON payload missing expected fields.
    #[error("{0}")]
    InvalidResponse(&'static str),

    /// Failed to parse an ISO-8601 `expires_at` timestamp.
    #[error("invalid expires_at timestamp {value:?}: {source}")]
    InvalidTimestamp {
        value: String,
        #[source]
        source: jiff::Error,
    },
}

/// Resolved runtime configuration for minting and caching a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub app_id: String,
    pub installation_id: String,
    pub private_key_path: PathBuf,
    pub cache_path: PathBuf,
    pub api_base: String,
}

/// Common CLI flags accepted by both `token` and `git-credential`.
#[derive(Debug, Default, Clone, Args)]
pub struct CommonArgs {
    /// Directory containing app-id, installation-id, private-key.pem
    #[arg(long)]
    pub config_dir: Option<String>,

    /// GitHub App ID override
    #[arg(long)]
    pub app_id: Option<String>,

    /// GitHub App installation ID override
    #[arg(long)]
    pub installation_id: Option<String>,

    /// GitHub App private key PEM path override
    #[arg(long)]
    pub private_key: Option<String>,

    /// Token cache file path override
    #[arg(long)]
    pub cache_file: Option<String>,

    /// GitHub API base URL override
    #[arg(long)]
    pub api_base: Option<String>,
}

/// Action passed to `git-credential`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CredentialAction {
    Get,
    Store,
    Erase,
}

/// Snapshot of environment variables used during configuration resolution.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EnvVars {
    pub github_app_dir: Option<String>,
    pub github_app_id: Option<String>,
    pub github_app_installation_id: Option<String>,
    pub github_app_private_key: Option<String>,
    pub github_app_token_cache: Option<String>,
    pub github_api_base: Option<String>,
    pub xdg_runtime_dir: Option<String>,
    pub home: Option<PathBuf>,
}

impl EnvVars {
    /// Capture relevant environment variables from the current process.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            github_app_dir: env::var("GITHUB_APP_DIR").ok(),
            github_app_id: env::var("GITHUB_APP_ID").ok(),
            github_app_installation_id: env::var("GITHUB_APP_INSTALLATION_ID").ok(),
            github_app_private_key: env::var("GITHUB_APP_PRIVATE_KEY").ok(),
            github_app_token_cache: env::var("GITHUB_APP_TOKEN_CACHE").ok(),
            github_api_base: env::var("GITHUB_API_BASE").ok(),
            xdg_runtime_dir: env::var("XDG_RUNTIME_DIR").ok(),
            home: env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        }
    }
}

/// Execution context passed to CLI command handlers.
#[derive(Debug, Clone, Copy)]
pub struct RunContext<'a> {
    pub env: &'a EnvVars,
    pub uid: u32,
    pub now: f64,
}

#[derive(Serialize)]
struct JwtPayload<'a> {
    iat: i64,
    exp: i64,
    iss: &'a str,
}

#[derive(Deserialize)]
struct TokenResponse {
    token: Option<String>,
    expires_at: Option<String>,
}

#[derive(Deserialize)]
struct CachedToken {
    token: String,
    expires_at: f64,
}

/// Encode bytes as unpadded URL-safe base64.
#[must_use]
pub fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Return the current POSIX epoch timestamp in seconds as `f64`.
#[must_use]
pub fn current_epoch_secs() -> f64 {
    timestamp_to_epoch_f64(Timestamp::now())
}

#[expect(clippy::cast_precision_loss)]
fn timestamp_to_epoch_f64(ts: Timestamp) -> f64 {
    (ts.as_second() as f64) + f64::from(ts.subsec_nanosecond()) / 1_000_000_000.0
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

fn pick<'a>(cli: Option<&'a str>, env_val: Option<&'a str>) -> Option<&'a str> {
    non_empty(cli).or_else(|| non_empty(env_val))
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    let Some(dir) = home else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        dir.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        dir.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

fn io_err(context: impl Into<String>, source: io::Error) -> TokenError {
    TokenError::Io {
        context: context.into(),
        source,
    }
}

fn json_err(context: impl Into<String>, source: serde_json::Error) -> TokenError {
    TokenError::Json {
        context: context.into(),
        source,
    }
}

fn ensure_parent_dir(path: &Path) -> Result<&Path, TokenError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| {
        io_err(
            format!("failed to create directory {}", parent.display()),
            err,
        )
    })?;
    Ok(parent)
}

fn open_lock_file(cache_path: &Path) -> Result<File, TokenError> {
    ensure_parent_dir(cache_path)?;
    let mut lock_os = cache_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .open(&lock_path)
        .map_err(|err| {
            io_err(
                format!("failed to open lock file {}", lock_path.display()),
                err,
            )
        })?;
    lock_file
        .lock()
        .map_err(|err| io_err(format!("failed to lock {}", lock_path.display()), err))?;
    Ok(lock_file)
}

fn load_rsa_key_pair(private_key_path: &Path) -> Result<RsaKeyPair, TokenError> {
    let pem_bytes = fs::read(private_key_path).map_err(|err| {
        io_err(
            format!("failed to read private key {}", private_key_path.display()),
            err,
        )
    })?;
    let parsed = pem::parse(&pem_bytes).map_err(|source| TokenError::Pem {
        path: private_key_path.to_path_buf(),
        source,
    })?;
    let key_result = match parsed.tag() {
        "PRIVATE KEY" => RsaKeyPair::from_pkcs8(parsed.contents()),
        "RSA PRIVATE KEY" => RsaKeyPair::from_der(parsed.contents()),
        other => {
            return Err(TokenError::UnsupportedPemTag {
                path: private_key_path.to_path_buf(),
                tag: other.to_owned(),
            });
        }
    };
    key_result.map_err(|err| TokenError::InvalidPrivateKey {
        path: private_key_path.to_path_buf(),
        detail: err.to_string(),
    })
}

/// Create an RS256-signed GitHub App JWT using an in-process RSA key.
///
/// Supports both PKCS#8 (`PRIVATE KEY`) and PKCS#1 (`RSA PRIVATE KEY`) PEM files.
///
/// # Errors
/// Returns [`TokenError`] if the key file cannot be read or parsed, if JSON
/// serialization fails, or if signing fails.
pub fn make_jwt(app_id: &str, private_key_path: &Path, now: i64) -> Result<String, TokenError> {
    let payload_json = serde_json::to_vec(&JwtPayload {
        iat: now - JWT_IAT_SKEW_SECS,
        exp: now + JWT_TTL_SECS,
        iss: app_id,
    })
    .map_err(|err| json_err("failed to serialize JWT payload", err))?;

    let signing_input = format!("{}.{}", b64url(JWT_HEADER_JSON), b64url(&payload_json));
    let key_pair = load_rsa_key_pair(private_key_path)?;
    let mut signature = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|err| TokenError::Signing(err.to_string()))?;

    Ok(format!("{signing_input}.{}", b64url(&signature)))
}

/// Parse an ISO-8601 / RFC 3339 timestamp string into POSIX epoch seconds.
///
/// # Errors
/// Returns [`TokenError::InvalidTimestamp`] if `value` cannot be parsed.
pub fn parse_expires_at(value: &str) -> Result<f64, TokenError> {
    value
        .parse()
        .map(timestamp_to_epoch_f64)
        .map_err(|source| TokenError::InvalidTimestamp {
            value: value.to_owned(),
            source,
        })
}

fn build_http_agent() -> Agent {
    // Reuse `ring` (already linked for RS256 JWT signing) instead of pulling in
    // `aws-lc-sys` and its native build toolchain solely for post-quantum KX.
    #[allow(deprecated)]
    let crypto_provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_config = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(crypto_provider)
        .build();
    Agent::config_builder()
        .timeout_global(Some(HTTP_TIMEOUT))
        .tls_config(tls_config)
        .build()
        .new_agent()
}

/// Exchange a GitHub App JWT for an installation access token and expiry epoch.
///
/// # Errors
/// Returns [`TokenError`] if the HTTP request fails, the body is not valid
/// JSON, `token` or `expires_at` is missing/empty, or `expires_at` is invalid.
pub fn exchange_installation_token(
    jwt_token: &str,
    installation_id: &str,
    api_base: &str,
) -> Result<(String, f64), TokenError> {
    let url = format!(
        "{}/app/installations/{installation_id}/access_tokens",
        api_base.trim_end_matches('/')
    );
    let body = build_http_agent()
        .post(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {jwt_token}"))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "github-app-token")
        .send("{}")
        .and_then(|mut resp| resp.body_mut().read_to_vec())
        .map_err(|err| TokenError::Http(Box::new(err)))?;
    let data: TokenResponse = serde_json::from_slice(&body)
        .map_err(|err| json_err("failed to parse GitHub JSON response", err))?;

    let token = data
        .token
        .filter(|s| !s.is_empty())
        .ok_or(TokenError::InvalidResponse(
            "GitHub response did not include an installation token",
        ))?;
    let expires_at =
        data.expires_at
            .filter(|s| !s.is_empty())
            .ok_or(TokenError::InvalidResponse(
                "GitHub response did not include expires_at",
            ))?;

    Ok((token, parse_expires_at(&expires_at)?))
}

/// Return the current process's real UID via `rustix::process::getuid()`.
#[must_use]
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Compute the default cache file path for a given App and installation ID.
#[must_use]
pub fn default_cache_path(
    app_id: &str,
    installation_id: &str,
    xdg_runtime_dir: Option<&str>,
    uid: u32,
) -> PathBuf {
    let runtime_dir = non_empty(xdg_runtime_dir).map_or_else(env::temp_dir, PathBuf::from);
    let digest = digest::digest(
        &digest::SHA256,
        format!("{app_id}:{installation_id}").as_bytes(),
    );
    let short_hex = hex::encode(&digest.as_ref()[..6]);
    runtime_dir.join(format!("github-app-token-{uid}-{short_hex}.json"))
}

/// Resolve configuration from CLI flags, environment variables, and config files.
///
/// Returns `None` if any required credential (`app-id`, `installation-id`, or
/// an existing `private-key.pem` file) is missing.
#[must_use]
pub fn resolve_config(args: &CommonArgs, env: &EnvVars, uid: u32) -> Option<AppConfig> {
    let config_dir = match pick(args.config_dir.as_deref(), env.github_app_dir.as_deref()) {
        Some(dir) => expand_tilde(dir, env.home.as_deref()),
        None => env.home.as_ref()?.join(".config").join("github-app"),
    };
    let read_id = |cli: Option<&str>, env_val: Option<&str>, file| {
        pick(cli, env_val)
            .map(str::to_owned)
            .or_else(|| fs::read_to_string(config_dir.join(file)).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };

    let app_id = read_id(
        args.app_id.as_deref(),
        env.github_app_id.as_deref(),
        "app-id",
    )?;
    let installation_id = read_id(
        args.installation_id.as_deref(),
        env.github_app_installation_id.as_deref(),
        "installation-id",
    )?;
    let private_key_path = pick(
        args.private_key.as_deref(),
        env.github_app_private_key.as_deref(),
    )
    .map_or_else(
        || config_dir.join("private-key.pem"),
        |raw| expand_tilde(raw, env.home.as_deref()),
    );
    if !private_key_path.is_file() {
        return None;
    }

    let cache_path = pick(
        args.cache_file.as_deref(),
        env.github_app_token_cache.as_deref(),
    )
    .map_or_else(
        || {
            default_cache_path(
                &app_id,
                &installation_id,
                env.xdg_runtime_dir.as_deref(),
                uid,
            )
        },
        |raw| expand_tilde(raw, env.home.as_deref()),
    );
    let api_base = pick(args.api_base.as_deref(), env.github_api_base.as_deref())
        .unwrap_or(DEFAULT_API_BASE)
        .to_owned();

    Some(AppConfig {
        app_id,
        installation_id,
        private_key_path,
        cache_path,
        api_base,
    })
}

fn read_cached_token(cache_path: &Path, now: f64) -> Option<String> {
    let cached: CachedToken = serde_json::from_slice(&fs::read(cache_path).ok()?).ok()?;
    (cached.expires_at.is_finite()
        && !cached.token.is_empty()
        && cached.expires_at - now > SAFETY_MARGIN_SECONDS)
        .then_some(cached.token)
}

fn write_cached_token(cache_path: &Path, token: &str, expires_at: f64) -> Result<(), TokenError> {
    let parent = ensure_parent_dir(cache_path)?;
    let file_name = cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("token-cache.json");
    let mut temp = TempFileBuilder::new()
        .prefix(&format!(".{file_name}."))
        .permissions(Permissions::from_mode(PRIVATE_FILE_MODE))
        .tempfile_in(parent)
        .map_err(|err| {
            io_err(
                format!("failed to create temp cache file in {}", parent.display()),
                err,
            )
        })?;

    let payload = serde_json::to_vec(&json!({ "token": token, "expires_at": expires_at }))
        .map_err(|err| json_err("failed to serialize cached token", err))?;

    temp.write_all(&payload)
        .and_then(|()| temp.flush())
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| io_err("failed to write temp cache file", err))?;
    // Enforce exact 0600 even under unusual umasks (matching Python's os.chmod).
    temp.as_file()
        .set_permissions(Permissions::from_mode(PRIVATE_FILE_MODE))
        .map_err(|err| io_err("failed to set 0600 permissions on cache file", err))?;
    temp.persist(cache_path).map_err(|err| {
        io_err(
            format!("failed to persist cache file {}", cache_path.display()),
            err.error,
        )
    })?;
    Ok(())
}

/// Return a valid installation access token, reusing the cache outside the safety margin.
///
/// # Errors
/// Returns [`TokenError`] if locking fails, JWT creation fails, the GitHub API
/// exchange fails, or the refreshed token cannot be written to the cache.
#[expect(clippy::cast_possible_truncation)]
pub fn get_token(config: &AppConfig, force_refresh: bool, now: f64) -> Result<String, TokenError> {
    let lock_file = open_lock_file(&config.cache_path)?;
    if !force_refresh && let Some(cached) = read_cached_token(&config.cache_path, now) {
        return Ok(cached);
    }

    let jwt_token = make_jwt(&config.app_id, &config.private_key_path, now.trunc() as i64)?;
    let (token, expires_at) =
        exchange_installation_token(&jwt_token, &config.installation_id, &config.api_base)?;
    write_cached_token(&config.cache_path, &token, expires_at)?;
    drop(lock_file);
    Ok(token)
}

/// Delete the cached token file while holding its advisory lock.
///
/// # Errors
/// Returns [`TokenError`] if locking fails or removing the cache file fails
/// with an error other than `NotFound`.
pub fn erase_cached_token(cache_path: &Path) -> Result<(), TokenError> {
    let lock_file = open_lock_file(cache_path)?;
    let res = match fs::remove_file(cache_path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_err(
            format!("failed to remove cache file {}", cache_path.display()),
            err,
        )),
        _ => Ok(()),
    };
    drop(lock_file);
    res
}

fn parse_credential_input(reader: impl BufRead) -> HashMap<String, String> {
    reader
        .lines()
        .map_while(Result::ok)
        .map(|line| line.trim_end_matches(['\r', '\n']).to_owned())
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            line.split_once('=')
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// Execute the `token` subcommand against explicit I/O streams and context.
pub fn run_token(
    args: &CommonArgs,
    optional: bool,
    force_refresh: bool,
    ctx: RunContext<'_>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> ExitCode {
    let Some(config) = resolve_config(args, ctx.env, ctx.uid) else {
        if optional {
            return ExitCode::SUCCESS;
        }
        let _ = writeln!(stderr, "{MISSING_CREDENTIALS_MSG}");
        return ExitCode::FAILURE;
    };

    match get_token(&config, force_refresh, ctx.now) {
        Ok(token) => {
            let _ = writeln!(stdout, "{token}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            let _ = writeln!(stderr, "github-app-token: failed to mint token: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Execute the `git-credential` subcommand against explicit I/O streams and context.
pub fn run_git_credential(
    action: CredentialAction,
    args: &CommonArgs,
    ctx: RunContext<'_>,
    stdin: impl BufRead,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> ExitCode {
    if action == CredentialAction::Store {
        return ExitCode::SUCCESS;
    }

    let config = resolve_config(args, ctx.env, ctx.uid);
    if action == CredentialAction::Erase {
        if let Some(cfg) = config
            && let Err(err) = erase_cached_token(&cfg.cache_path)
        {
            let _ = writeln!(stderr, "github-app-token: failed to erase cache: {err}");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let attrs = parse_credential_input(stdin);
    if attrs.get("protocol").map(String::as_str) != Some("https")
        || attrs.get("host").map(String::as_str) != Some("github.com")
    {
        return ExitCode::SUCCESS;
    }
    let Some(cfg) = config else {
        return ExitCode::SUCCESS;
    };

    match get_token(&cfg, false, ctx.now) {
        Ok(token) => {
            let _ = write!(stdout, "username=x-access-token\npassword={token}\n");
            ExitCode::SUCCESS
        }
        Err(err) => {
            let _ = writeln!(stderr, "github-app-token: failed to mint token: {err}");
            ExitCode::FAILURE
        }
    }
}
