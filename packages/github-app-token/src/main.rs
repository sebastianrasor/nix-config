//! Mint and cache short-lived GitHub App installation tokens.

use std::env;
use std::fs::{DirBuilder, File, Permissions};
use std::io::{BufRead, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use aws_lc_rs::digest;
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fs_err as fs;
use jiff::{SignedDuration, Timestamp};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::Builder as TempFileBuilder;
use ureq::Agent;
use url::{Host, Url};

const DEFAULT_API_BASE: &str = "https://api.github.com";
// Proactively refresh tokens within 5 minutes of expiry.
const SAFETY_MARGIN: SignedDuration = SignedDuration::from_mins(5);
// Bound token-exchange latency during interactive git/gh calls.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const PRIVATE_FILE_MODE: u32 = 0o600;
const PRIVATE_DIR_MODE: u32 = 0o700;
// Six low bits represent group and other POSIX permission bits (`0o077`).
const PRIVATE_TRAILING_ZERO_BITS: u32 = 6;
// Cap HTTP error bodies included in diagnostics.
const MAX_ERROR_BODY_BYTES: u64 = 1024;
// GitHub recommends backdating `iat` by 60s and caps JWT lifetime at 600s (60 + 540).
const JWT_IAT_SKEW_SECS: i64 = 60;
const JWT_TTL_SECS: i64 = 540;
const MISSING_CREDENTIALS_MSG: &str =
    "missing GitHub App credentials (app-id, installation-id, private-key.pem)";

#[derive(Debug, Parser)]
#[command(
    name = "github-app-token",
    about = "Mint and cache short-lived GitHub App installation tokens"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print an installation access token
    Token(TokenArgs),
    #[command(about = "Git credential helper for https://github.com")]
    GitCredential {
        #[command(flatten)]
        common: CommonArgs,
        action: CredentialAction,
    },
}

#[derive(Debug, Default, Clone, Args)]
struct TokenArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Exit 0 with empty stdout when credentials are not configured
    #[arg(long)]
    optional: bool,
    /// Bypass cache and mint a fresh token
    #[arg(long)]
    force_refresh: bool,
}

#[derive(Debug, Default, Clone, Args)]
struct CommonArgs {
    /// Directory containing app-id, installation-id, private-key.pem
    #[arg(
        long,
        env = "GITHUB_APP_DIR",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    config_dir: Option<PathBuf>,
    /// GitHub App ID override
    #[arg(long, env = "GITHUB_APP_ID")]
    app_id: Option<String>,
    /// GitHub App installation ID override
    #[arg(long, env = "GITHUB_APP_INSTALLATION_ID")]
    installation_id: Option<String>,
    /// GitHub App private key PEM path override
    #[arg(
        long,
        env = "GITHUB_APP_PRIVATE_KEY",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    private_key: Option<PathBuf>,
    /// Token cache file path override
    #[arg(
        long,
        env = "GITHUB_APP_TOKEN_CACHE",
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    cache_file: Option<PathBuf>,
    /// GitHub API base URL override
    #[arg(long, env = "GITHUB_API_BASE")]
    api_base: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CredentialAction {
    Get,
    Store,
    Erase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachePolicy {
    UseCache,
    ForceRefresh,
}

#[derive(Debug, Clone)]
struct RunEnv {
    home: Option<PathBuf>,
    config_home: Option<PathBuf>,
    runtime_dir: Option<PathBuf>,
    uid: u32,
    now: Timestamp,
}

impl RunEnv {
    fn current() -> Self {
        Self {
            home: dirs::home_dir(),
            config_home: dirs::config_dir(),
            runtime_dir: dirs::runtime_dir(),
            uid: rustix::process::getuid().as_raw(),
            now: Timestamp::now(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheDirPolicy {
    RequirePrivate,
    Explicit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppConfig {
    app_id: String,
    installation_id: u64,
    private_key_path: PathBuf,
    cache_path: PathBuf,
    cache_dir_policy: CacheDirPolicy,
    uid: u32,
    api_base: Url,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct JwtClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct TokenRecord {
    token: String,
    expires_at: Timestamp,
}

#[derive(Debug, Default)]
struct CredentialInput {
    protocol: Option<String>,
    host: Option<String>,
}

impl CredentialInput {
    fn is_github_https(&self) -> bool {
        self.protocol.as_deref() == Some("https") && self.host.as_deref() == Some("github.com")
    }

    fn conflicts_with_github_https(&self) -> bool {
        self.protocol.as_deref().is_some_and(|p| p != "https")
            || self.host.as_deref().is_some_and(|h| h != "github.com")
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn non_empty_path(value: Option<&Path>) -> Option<&Path> {
    value.filter(|p| !p.as_os_str().is_empty())
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    shellexpand::path::tilde_with_context(path, || home).into_owned()
}

fn validate_token(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty(),
        "GitHub response did not include an installation token"
    );
    ensure!(
        !token.contains(['\r', '\n']),
        "installation token contains forbidden control newline characters"
    );
    Ok(())
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

fn validate_api_base(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).with_context(|| format!("invalid GitHub API base URL {raw:?}"))?;
    ensure!(
        !url.cannot_be_a_base() && url.query().is_none() && url.fragment().is_none(),
        "GitHub API base URL must not contain a query, fragment, or opaque path: {raw:?}"
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && is_loopback_host(&url)),
        "GitHub API base URL must use https:// (or http:// on loopback): {raw:?}"
    );
    Ok(url)
}

fn default_cache_path(
    app_id: &str,
    installation_id: u64,
    runtime_dir: Option<&Path>,
    uid: u32,
) -> PathBuf {
    // Always isolate cache/lock files inside a dedicated 0700 per-user directory so
    // neither world-writable `/tmp` nor a `0750` `XDG_RUNTIME_DIR` (e.g. `RuntimeDirectoryMode`)
    // can expose or reject cache files.
    let base = non_empty_path(runtime_dir)
        .map_or_else(env::temp_dir, Path::to_path_buf)
        .join(format!("github-app-token-{uid}"));
    let d = digest::digest(
        &digest::SHA256,
        format!("{app_id}:{installation_id}").as_bytes(),
    );
    // 12 hex chars (48 bits) keeps filenames short while isolating installations.
    base.join(format!(
        "github-app-token-{uid}-{}.json",
        hex::encode(&d.as_ref()[..6])
    ))
}

fn ensure_private_dir(dir: &Path, expected_uid: u32) -> Result<()> {
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    match DirBuilder::new().mode(PRIVATE_DIR_MODE).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to create private cache directory {}", dir.display())
            });
        }
    }
    let fd = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| {
        format!(
            "failed to open private cache directory {} without following symlinks",
            dir.display()
        )
    })?;
    let st =
        fstat(&fd).with_context(|| format!("failed to stat cache directory {}", dir.display()))?;
    ensure!(
        FileType::from_raw_mode(st.st_mode) == FileType::Directory,
        "cache path parent {} is not a directory",
        dir.display()
    );
    ensure!(
        st.st_uid == expected_uid,
        "cache directory {} is owned by uid {}, expected {expected_uid}",
        dir.display(),
        st.st_uid
    );
    ensure!(
        st.st_mode.trailing_zeros() >= PRIVATE_TRAILING_ZERO_BITS,
        "cache directory {} has unsafe permissions {:04o}; expected 0700",
        dir.display(),
        st.st_mode & 0o777
    );
    Ok(())
}

fn prepare_cache_parent(
    cache_path: &Path,
    policy: CacheDirPolicy,
    expected_uid: u32,
) -> Result<&Path> {
    let parent = cache_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match policy {
        CacheDirPolicy::RequirePrivate => ensure_private_dir(parent, expected_uid)?,
        CacheDirPolicy::Explicit => fs::create_dir_all(parent)?,
    }
    Ok(parent)
}

fn verify_private_file(file: &File, path: &Path, expected_uid: u32) -> Result<()> {
    let st = fstat(file).with_context(|| format!("failed to stat {}", path.display()))?;
    ensure!(
        FileType::from_raw_mode(st.st_mode) == FileType::RegularFile,
        "{} is not a regular file",
        path.display()
    );
    ensure!(
        st.st_uid == expected_uid,
        "{} is owned by uid {}, expected {expected_uid}",
        path.display(),
        st.st_uid
    );
    ensure!(
        st.st_mode.trailing_zeros() >= PRIVATE_TRAILING_ZERO_BITS,
        "{} has unsafe permissions {:04o}; expected 0600",
        path.display(),
        st.st_mode & 0o777
    );
    Ok(())
}

fn enforce_private_mode(file: &File, path: &Path) -> Result<()> {
    // Enforce exact 0600 even under unusual umasks.
    file.set_permissions(Permissions::from_mode(PRIVATE_FILE_MODE))
        .with_context(|| format!("failed to set 0600 permissions on {}", path.display()))
}

fn open_lock_file(cache_path: &Path, policy: CacheDirPolicy, expected_uid: u32) -> Result<File> {
    prepare_cache_parent(cache_path, policy, expected_uid)?;
    let lock_path = cache_path.with_added_extension("lock");
    let fd = openat(
        CWD,
        &lock_path,
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(PRIVATE_FILE_MODE),
    )
    .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;
    let file = File::from(fd);
    verify_private_file(&file, &lock_path, expected_uid)?;
    enforce_private_mode(&file, &lock_path)?;
    file.lock()
        .with_context(|| format!("failed to lock {}", lock_path.display()))?;
    Ok(file)
}

fn read_cached_token(
    cache_path: &Path,
    expected_uid: u32,
    now: Timestamp,
) -> Result<Option<String>> {
    let fd = match openat(
        CWD,
        cache_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to open cache file {}", cache_path.display()));
        }
    };
    let file = File::from(fd);
    verify_private_file(&file, cache_path, expected_uid)?;
    let Ok(cached) = serde_json::from_reader::<_, TokenRecord>(file) else {
        return Ok(None);
    };
    if cached.token.is_empty() {
        return Ok(None);
    }
    validate_token(&cached.token)?;
    Ok((now.duration_until(cached.expires_at) > SAFETY_MARGIN).then_some(cached.token))
}

fn write_cached_token(
    cache_path: &Path,
    policy: CacheDirPolicy,
    expected_uid: u32,
    record: &TokenRecord,
) -> Result<()> {
    validate_token(&record.token)?;
    let parent = prepare_cache_parent(cache_path, policy, expected_uid)?;
    let name = cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("token-cache.json");
    let mut temp = TempFileBuilder::new()
        .prefix(&format!(".{name}."))
        .tempfile_in(parent)
        .with_context(|| format!("failed to create temp cache file in {}", parent.display()))?;
    serde_json::to_writer(&mut temp, record).context("failed to serialize cached token")?;
    temp.as_file()
        .sync_all()
        .context("failed to sync temp cache file")?;
    enforce_private_mode(temp.as_file(), temp.path())?;
    temp.persist(cache_path)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to persist cache file {}", cache_path.display()))?;
    Ok(())
}

fn read_bounded_body(resp: &mut ureq::http::Response<ureq::Body>) -> String {
    let mut buf = Vec::new();
    if let Err(err) = resp
        .body_mut()
        .as_reader()
        .take(MAX_ERROR_BODY_BYTES + 1)
        .read_to_end(&mut buf)
    {
        return format!("<failed to read body: {err}>");
    }
    let limit = usize::try_from(MAX_ERROR_BODY_BYTES).unwrap_or(1024);
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    if truncated {
        format!("{trimmed}... (truncated)")
    } else {
        trimmed.to_owned()
    }
}

impl AppConfig {
    fn resolve(args: &CommonArgs, rt: &RunEnv) -> Result<Option<Self>> {
        let config_dir = non_empty_path(args.config_dir.as_deref())
            .map(|p| expand_tilde(p, rt.home.as_deref()))
            .or_else(|| rt.config_home.as_deref().map(|d| d.join("github-app")));
        let read_id = |explicit: Option<&str>, file: &str| -> Result<Option<String>> {
            if let Some(val) = non_empty_trimmed(explicit) {
                return Ok(Some(val.to_owned()));
            }
            let Some(dir) = config_dir.as_deref() else {
                return Ok(None);
            };
            let path = dir.join(file);
            match fs::read_to_string(&path) {
                Ok(raw) => Ok(non_empty_trimmed(Some(&raw)).map(str::to_owned)),
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err.into()),
            }
        };

        let explicit_key = non_empty_path(args.private_key.as_deref())
            .map(|p| expand_tilde(p, rt.home.as_deref()));
        let key_is_explicit = explicit_key.is_some();
        let (Some(app_id), Some(raw_installation_id), Some(private_key_path)) = (
            read_id(args.app_id.as_deref(), "app-id")?,
            read_id(args.installation_id.as_deref(), "installation-id")?,
            explicit_key.or_else(|| config_dir.as_deref().map(|d| d.join("private-key.pem"))),
        ) else {
            return Ok(None);
        };
        match fs::metadata(&private_key_path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) if key_is_explicit => {
                bail!(
                    "explicit private key path is not a regular file: {}",
                    private_key_path.display()
                );
            }
            Ok(_) => return Ok(None),
            Err(err) if err.kind() == ErrorKind::NotFound && !key_is_explicit => {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        }
        ensure!(
            raw_installation_id.bytes().all(|b| b.is_ascii_digit()),
            "invalid installation ID {raw_installation_id:?}: expected unsigned integer"
        );
        let installation_id = raw_installation_id.parse().with_context(|| {
            format!("invalid installation ID {raw_installation_id:?}: expected unsigned integer")
        })?;
        let (cache_path, cache_dir_policy) = non_empty_path(args.cache_file.as_deref())
            .map_or_else(
                || {
                    (
                        default_cache_path(
                            &app_id,
                            installation_id,
                            rt.runtime_dir.as_deref(),
                            rt.uid,
                        ),
                        CacheDirPolicy::RequirePrivate,
                    )
                },
                |p| {
                    (
                        expand_tilde(p, rt.home.as_deref()),
                        CacheDirPolicy::Explicit,
                    )
                },
            );
        let api_base = validate_api_base(
            non_empty_trimmed(args.api_base.as_deref()).unwrap_or(DEFAULT_API_BASE),
        )?;
        Ok(Some(Self {
            app_id,
            installation_id,
            private_key_path,
            cache_path,
            cache_dir_policy,
            uid: rt.uid,
            api_base,
        }))
    }

    fn make_jwt(&self, now: Timestamp) -> Result<String> {
        let pem_bytes = fs::read(&self.private_key_path)?;
        let key = EncodingKey::from_rsa_pem(&pem_bytes).with_context(|| {
            format!(
                "invalid RSA PEM private key {}",
                self.private_key_path.display()
            )
        })?;
        let claims = JwtClaims {
            iat: now.as_second() - JWT_IAT_SKEW_SECS,
            exp: now.as_second() + JWT_TTL_SECS,
            iss: self.app_id.clone(),
        };
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
            .context("failed to sign JWT")
    }

    fn exchange_installation_token(&self, jwt_token: &str) -> Result<TokenRecord> {
        let mut url = self.api_base.clone();
        url.path_segments_mut()
            .map_err(|()| anyhow!("GitHub API base URL cannot be a base: {}", self.api_base))?
            .pop_if_empty()
            .extend([
                "app",
                "installations",
                &self.installation_id.to_string(),
                "access_tokens",
            ]);
        let agent = Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .new_agent();
        let mut resp = agent
            .post(url.as_str())
            .header("Accept", "application/vnd.github+json")
            .header("Authorization", format!("Bearer {jwt_token}"))
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "github-app-token")
            .send_json(json!({}))
            .context("HTTP request failed")?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = read_bounded_body(&mut resp);
            if body.is_empty() {
                bail!("GitHub API returned HTTP {status}");
            }
            bail!("GitHub API returned HTTP {status}: {body}");
        }
        let data: TokenRecord = resp
            .body_mut()
            .read_json()
            .context("failed to parse GitHub JSON response")?;
        validate_token(&data.token)?;
        Ok(data)
    }

    fn get_token(&self, policy: CachePolicy, now: Timestamp) -> Result<String> {
        let _lock = open_lock_file(&self.cache_path, self.cache_dir_policy, self.uid)?;
        if policy == CachePolicy::UseCache
            && let Some(cached) = read_cached_token(&self.cache_path, self.uid, now)?
        {
            return Ok(cached);
        }
        let jwt = self.make_jwt(now)?;
        let record = self.exchange_installation_token(&jwt)?;
        write_cached_token(&self.cache_path, self.cache_dir_policy, self.uid, &record)?;
        Ok(record.token)
    }

    fn erase_cached_token(&self) -> Result<()> {
        let _lock = open_lock_file(&self.cache_path, self.cache_dir_policy, self.uid)?;
        match fs::remove_file(&self.cache_path) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }
}

fn parse_credential_input(reader: impl BufRead) -> Result<CredentialInput> {
    let mut input = CredentialInput::default();
    for line in reader.lines() {
        let line = line.context("failed to read git credential request from stdin")?;
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        match line.split_once('=') {
            Some(("protocol", v)) => input.protocol = Some(v.to_owned()),
            Some(("host", v)) => input.host = Some(v.to_owned()),
            _ => {}
        }
    }
    Ok(input)
}

fn run_token(args: &TokenArgs, rt: &RunEnv, mut stdout: impl Write) -> Result<()> {
    let Some(cfg) = AppConfig::resolve(&args.common, rt)? else {
        ensure!(args.optional, "{MISSING_CREDENTIALS_MSG}");
        return Ok(());
    };
    let policy = if args.force_refresh {
        CachePolicy::ForceRefresh
    } else {
        CachePolicy::UseCache
    };
    let token = cfg
        .get_token(policy, rt.now)
        .context("failed to mint token")?;
    writeln!(stdout, "{token}").context("failed to write token")
}

fn run_git_credential(
    action: CredentialAction,
    args: &CommonArgs,
    rt: &RunEnv,
    stdin: impl BufRead,
    mut stdout: impl Write,
) -> Result<()> {
    if action == CredentialAction::Store {
        return Ok(());
    }
    let input = parse_credential_input(stdin)?;
    if action == CredentialAction::Erase {
        if !input.conflicts_with_github_https()
            && let Some(cfg) = AppConfig::resolve(args, rt)?
        {
            cfg.erase_cached_token().context("failed to erase cache")?;
        }
        return Ok(());
    }
    if !input.is_github_https() {
        return Ok(());
    }
    let Some(cfg) = AppConfig::resolve(args, rt)? else {
        return Ok(());
    };
    let token = cfg
        .get_token(CachePolicy::UseCache, rt.now)
        .context("failed to mint token")?;
    validate_token(&token)?;
    write!(stdout, "username=x-access-token\npassword={token}\n")
        .context("failed to write credentials")
}

fn run(
    cli: &Cli,
    rt: &RunEnv,
    stdin: impl BufRead,
    stdout: impl Write,
    mut stderr: impl Write,
) -> ExitCode {
    let res = match &cli.command {
        Commands::Token(args) => run_token(args, rt, stdout),
        Commands::GitCredential { common, action } => {
            run_git_credential(*action, common, rt, stdin, stdout)
        }
    };
    if let Err(err) = res {
        let _ = writeln!(stderr, "github-app-token: {err:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    run(
        &Cli::parse(),
        &RunEnv::current(),
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        std::io::stderr().lock(),
    )
}

#[cfg(test)]
mod tests;
