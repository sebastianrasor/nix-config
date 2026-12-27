//! Mint and cache short-lived GitHub App installation tokens.

use std::env;
use std::fs::{File, Permissions};
use std::io::{BufRead, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use aws_lc_rs::digest;
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fs_err as fs;
use fs_err::os::unix::fs::OpenOptionsExt as _;
use jiff::{SignedDuration, Timestamp};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::Builder as TempFileBuilder;
use ureq::Agent;

const DEFAULT_API_BASE: &str = "https://api.github.com";
// Proactively refresh tokens within 5 minutes of expiry.
const SAFETY_MARGIN: SignedDuration = SignedDuration::from_mins(5);
// Bound token-exchange latency during interactive git/gh calls.
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const PRIVATE_FILE_MODE: u32 = 0o600;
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppConfig {
    app_id: String,
    installation_id: u64,
    private_key_path: PathBuf,
    cache_path: PathBuf,
    api_base: String,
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

fn non_empty_str(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

fn non_empty_path(value: Option<&Path>) -> Option<&Path> {
    value.filter(|p| !p.as_os_str().is_empty())
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    shellexpand::path::tilde_with_context(path, || home).into_owned()
}

fn default_cache_path(
    app_id: &str,
    installation_id: u64,
    runtime_dir: Option<&Path>,
    uid: u32,
) -> PathBuf {
    let base = non_empty_path(runtime_dir).map_or_else(env::temp_dir, Path::to_path_buf);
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

fn ensure_parent_dir(path: &Path) -> Result<&Path> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    Ok(parent)
}

fn enforce_private_mode(file: &File, path: &Path) -> Result<()> {
    // Enforce exact 0600 even under unusual umasks.
    file.set_permissions(Permissions::from_mode(PRIVATE_FILE_MODE))
        .with_context(|| format!("failed to set 0600 permissions on {}", path.display()))
}

fn open_lock_file(cache_path: &Path) -> Result<File> {
    ensure_parent_dir(cache_path)?;
    let lock_path = cache_path.with_added_extension("lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .open(&lock_path)?
        .into_file();
    enforce_private_mode(&file, &lock_path)?;
    file.lock()
        .with_context(|| format!("failed to lock {}", lock_path.display()))?;
    Ok(file)
}

fn read_cached_token(cache_path: &Path, now: Timestamp) -> Option<String> {
    let cached: TokenRecord = serde_json::from_slice(&fs::read(cache_path).ok()?).ok()?;
    (!cached.token.is_empty() && now.duration_until(cached.expires_at) > SAFETY_MARGIN)
        .then_some(cached.token)
}

fn write_cached_token(cache_path: &Path, record: &TokenRecord) -> Result<()> {
    let parent = ensure_parent_dir(cache_path)?;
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
    enforce_private_mode(temp.as_file(), cache_path)?;
    temp.persist(cache_path)
        .map_err(|err| err.error)
        .with_context(|| format!("failed to persist cache file {}", cache_path.display()))?;
    Ok(())
}

impl AppConfig {
    fn resolve(args: &CommonArgs, rt: &RunEnv) -> Result<Option<Self>> {
        let config_dir = non_empty_path(args.config_dir.as_deref())
            .map(|p| expand_tilde(p, rt.home.as_deref()))
            .or_else(|| rt.config_home.as_deref().map(|d| d.join("github-app")));
        let read_id = |explicit: Option<&str>, file: &str| {
            non_empty_str(explicit)
                .map(str::to_owned)
                .or_else(|| fs::read_to_string(config_dir.as_deref()?.join(file)).ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };

        let (Some(app_id), Some(raw_installation_id), Some(private_key_path)) = (
            read_id(args.app_id.as_deref(), "app-id"),
            read_id(args.installation_id.as_deref(), "installation-id"),
            non_empty_path(args.private_key.as_deref())
                .map(|p| expand_tilde(p, rt.home.as_deref()))
                .or_else(|| config_dir.as_deref().map(|d| d.join("private-key.pem"))),
        ) else {
            return Ok(None);
        };
        if !private_key_path.is_file() {
            return Ok(None);
        }
        ensure!(
            raw_installation_id.bytes().all(|b| b.is_ascii_digit()),
            "invalid installation ID {raw_installation_id:?}: expected unsigned integer"
        );
        let installation_id = raw_installation_id.parse().with_context(|| {
            format!("invalid installation ID {raw_installation_id:?}: expected unsigned integer")
        })?;
        let cache_path = non_empty_path(args.cache_file.as_deref()).map_or_else(
            || default_cache_path(&app_id, installation_id, rt.runtime_dir.as_deref(), rt.uid),
            |p| expand_tilde(p, rt.home.as_deref()),
        );
        Ok(Some(Self {
            app_id,
            installation_id,
            private_key_path,
            cache_path,
            api_base: non_empty_str(args.api_base.as_deref())
                .unwrap_or(DEFAULT_API_BASE)
                .to_owned(),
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
        let url = format!(
            "{}/app/installations/{}/access_tokens",
            self.api_base.trim_end_matches('/'),
            self.installation_id
        );
        let agent = Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .build()
            .new_agent();
        let data: TokenRecord = agent
            .post(&url)
            .header("Accept", "application/vnd.github+json")
            .header("Authorization", format!("Bearer {jwt_token}"))
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "github-app-token")
            .send_json(json!({}))
            .context("HTTP request failed")?
            .body_mut()
            .read_json()
            .context("failed to parse GitHub JSON response")?;
        ensure!(
            !data.token.is_empty(),
            "GitHub response did not include an installation token"
        );
        Ok(data)
    }

    fn get_token(&self, policy: CachePolicy, now: Timestamp) -> Result<String> {
        let _lock = open_lock_file(&self.cache_path)?;
        if policy == CachePolicy::UseCache
            && let Some(cached) = read_cached_token(&self.cache_path, now)
        {
            return Ok(cached);
        }
        let jwt = self.make_jwt(now)?;
        let record = self.exchange_installation_token(&jwt)?;
        write_cached_token(&self.cache_path, &record)?;
        Ok(record.token)
    }

    fn erase_cached_token(&self) -> Result<()> {
        let _lock = open_lock_file(&self.cache_path)?;
        match fs::remove_file(&self.cache_path) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }
}

fn parse_credential_input(reader: impl BufRead) -> CredentialInput {
    let mut input = CredentialInput::default();
    for line in reader.lines().map_while(std::result::Result::ok) {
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
    input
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
    let input = parse_credential_input(stdin);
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
