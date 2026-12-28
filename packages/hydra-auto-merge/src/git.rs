//! GitHub App token retrieval and bare-repo PR commit verification.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Args;
use secrecy::{ExposeSecret, SecretString};

use crate::github::Repo;

const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// CLI configuration for fetching GitHub App installation tokens via `github-app-token`.
#[derive(Debug, Clone, Args)]
pub struct GitHubAppConfig {
    #[arg(long, default_value = "/var/lib/hydra/github-app")]
    pub github_app_dir: PathBuf,
    #[arg(long)]
    pub app_id: Option<String>,
    #[arg(long)]
    pub installation_id: Option<String>,
    #[arg(long)]
    pub private_key: Option<PathBuf>,
}

impl GitHubAppConfig {
    /// Fetch a GitHub App installation token via `github-app-token`, or `Ok(None)` if unconfigured.
    ///
    /// # Errors
    /// Returns an error if spawning `github-app-token` fails, it exits non-zero, or output is non-UTF-8.
    pub fn fetch_token(&self) -> Result<Option<SecretString>> {
        let mut cmd = Command::new("github-app-token");
        cmd.args(["token", "--optional", "--config-dir"])
            .arg(&self.github_app_dir)
            .stdin(Stdio::null());
        for (flag, value) in [
            ("--app-id", self.app_id.as_deref().map(OsStr::new)),
            (
                "--installation-id",
                self.installation_id.as_deref().map(OsStr::new),
            ),
            (
                "--private-key",
                self.private_key.as_deref().map(Path::as_os_str),
            ),
        ] {
            if let Some(v) = value.filter(|s| !s.is_empty()) {
                cmd.arg(flag).arg(v);
            }
        }
        let stdout = run_checked(&mut cmd, "github-app-token", SUBPROCESS_TIMEOUT)?;
        let token = stdout.trim();
        Ok((!token.is_empty()).then(|| SecretString::from(token)))
    }
}

/// Reason a PR commit was skipped from fast-forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    ShaMismatch,
    InvalidParents,
    Outdated(String),
    MultiCommit(String),
    Unsigned,
}

impl SkipReason {
    #[must_use]
    pub const fn is_permanent_for_sha(&self) -> bool {
        matches!(self, Self::Unsigned | Self::InvalidParents)
    }
}

/// Inputs required to fetch and verify a PR head commit.
#[derive(Debug, Clone, Copy)]
pub struct VerifyRequest<'a> {
    pub repo: &'a Repo,
    pub pr_num: u64,
    pub head_sha: &'a str,
    pub main_sha: &'a str,
    pub token: &'a SecretString,
}

/// Remote git source for fetching a PR head ref.
#[derive(Debug, Clone, Copy)]
pub enum GitRemote<'a> {
    GitHub,
    Url(&'a str),
}

/// Return up to the first 12 Unicode scalar values of a SHA string without panicking.
#[must_use]
pub fn short_sha(sha: &str) -> &str {
    let end = sha.char_indices().nth(12).map_or(sha.len(), |(idx, _)| idx);
    &sha[..end]
}

/// Validate a Git object ID (40-char SHA-1 or 64-char SHA-256 hex).
fn is_valid_git_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn git_cmd(repo_dir: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.stdin(Stdio::null())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(dir) = repo_dir {
        cmd.arg("-C").arg(dir);
    }
    cmd
}

fn read_pipe_thread(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            let _ = reader.read_to_end(&mut buf);
        }
        buf
    })
}

fn run_with_timeout(cmd: &mut Command, label: &str, timeout: Duration) -> Result<Output> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn {label}"))?;
    let stdout_handle = read_pipe_thread(child.stdout.take());
    let stderr_handle = read_pipe_thread(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("failed waiting on {label}"))?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{label} timed out after {}s", timeout.as_secs());
        }
        thread::sleep(WAIT_POLL_INTERVAL);
    };
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn run_checked(cmd: &mut Command, label: &str, timeout: Duration) -> Result<String> {
    let output = run_with_timeout(cmd, label, timeout)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!("{label} failed: exit status {}", output.status);
        }
        bail!("{label} failed: {detail}");
    }
    String::from_utf8(output.stdout).with_context(|| format!("{label} stdout was not UTF-8"))
}

fn fetch_pr_head(repo_dir: &Path, req: &VerifyRequest<'_>, remote: GitRemote<'_>) -> Result<()> {
    let remote_url = match remote {
        GitRemote::GitHub => format!("https://github.com/{}.git", req.repo),
        GitRemote::Url(url) => url.to_owned(),
    };
    let mut cmd = git_cmd(Some(repo_dir));
    if matches!(remote, GitRemote::GitHub) {
        let basic = STANDARD.encode(format!("x-access-token:{}", req.token.expose_secret()));
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {basic}"),
            );
    }
    cmd.args([
        "fetch",
        "-q",
        "--depth=1",
        "--filter=blob:none",
        "--no-tags",
        &remote_url,
        &format!("refs/pull/{}/head", req.pr_num),
    ]);
    run_checked(&mut cmd, "git fetch", FETCH_TIMEOUT)?;
    Ok(())
}

fn parse_commit_parents(raw_commit: &str) -> Vec<&str> {
    let header = raw_commit
        .split_once("\n\n")
        .map_or(raw_commit, |(head, _)| head);
    header
        .lines()
        .filter_map(|line| line.strip_prefix("parent ")?.split_whitespace().next())
        .collect()
}

/// Fetch a PR head into a temporary bare repo and verify SHA, linearity, and SSH signature.
///
/// Returns `Ok(None)` when valid, or `Ok(Some(reason))` when rejected.
///
/// # Errors
/// Returns an error if `allowed_signers` is missing/not a file, tempdir creation fails,
/// or required git subprocesses fail.
pub fn verify_pr_commit(
    req: &VerifyRequest<'_>,
    allowed_signers: impl AsRef<Path>,
    remote: GitRemote<'_>,
) -> Result<Option<SkipReason>> {
    ensure!(
        is_valid_git_sha(req.head_sha),
        "invalid PR head SHA {:?}",
        req.head_sha
    );
    ensure!(
        is_valid_git_sha(req.main_sha),
        "invalid base branch SHA {:?}",
        req.main_sha
    );
    let allowed_signers = allowed_signers.as_ref();
    let meta = fs::metadata(allowed_signers).with_context(|| {
        format!(
            "cannot read allowed_signers file {}",
            allowed_signers.display()
        )
    })?;
    ensure!(
        meta.is_file(),
        "allowed_signers path is not a regular file: {}",
        allowed_signers.display()
    );

    let tmp_dir = tempfile::Builder::new()
        .prefix("hydra-auto-merge-")
        .tempdir()
        .context("failed to create temporary directory")?;
    let repo_dir = tmp_dir.path().join("repo.git");
    run_checked(
        git_cmd(None).args(["init", "--bare", "-q"]).arg(&repo_dir),
        "git init",
        SUBPROCESS_TIMEOUT,
    )?;
    fetch_pr_head(&repo_dir, req, remote)?;

    let fetched_sha = run_checked(
        git_cmd(Some(&repo_dir)).args(["rev-parse", "FETCH_HEAD"]),
        "git rev-parse",
        SUBPROCESS_TIMEOUT,
    )?;
    if fetched_sha.trim() != req.head_sha {
        return Ok(Some(SkipReason::ShaMismatch));
    }

    // Use `cat-file -p` rather than `git show`/`rev-list` because `--depth=1` shallow
    // grafts hide parent commits in high-level history commands.
    let raw_commit = run_checked(
        git_cmd(Some(&repo_dir)).args(["cat-file", "-p", req.head_sha]),
        "git cat-file",
        SUBPROCESS_TIMEOUT,
    )?;
    match parse_commit_parents(&raw_commit).as_slice() {
        [parent] if *parent == req.main_sha => {}
        [_] => return Ok(Some(SkipReason::Outdated(req.main_sha.to_owned()))),
        _ => return Ok(Some(SkipReason::InvalidParents)),
    }

    let mut signers_cfg = OsString::from("gpg.ssh.allowedSignersFile=");
    signers_cfg.push(allowed_signers);
    let mut verify_cmd = git_cmd(Some(&repo_dir));
    verify_cmd
        .args(["-c", "gpg.format=ssh", "-c"])
        .arg(&signers_cfg)
        .args(["verify-commit", req.head_sha]);
    let verify = run_with_timeout(&mut verify_cmd, "git verify-commit", SUBPROCESS_TIMEOUT)?;
    if !verify.status.success() {
        let stderr = String::from_utf8_lossy(&verify.stderr);
        tracing::debug!(
            pr = req.pr_num,
            sha = short_sha(req.head_sha),
            stderr = stderr.trim(),
            "git verify-commit failed"
        );
        return Ok(Some(SkipReason::Unsigned));
    }
    Ok(None)
}
