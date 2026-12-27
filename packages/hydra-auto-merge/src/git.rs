//! GitHub App token retrieval and bare-repo PR commit verification.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// Error returned by git or `github-app-token` subprocess operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GitError {
    #[error("failed to spawn {cmd}: {source}")]
    Spawn {
        cmd: String,
        #[source]
        source: io::Error,
    },

    #[error("{context}: {detail}")]
    CommandFailed { context: String, detail: String },

    #[error("failed to create temporary directory: {source}")]
    TempDir {
        #[source]
        source: io::Error,
    },

    #[error("{context}: {source}")]
    InvalidUtf8 {
        context: String,
        #[source]
        source: std::string::FromUtf8Error,
    },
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
    /// Returns `true` when this rejection stays valid as long as `head_sha` is unchanged.
    #[must_use]
    pub const fn is_permanent_for_sha(&self) -> bool {
        matches!(self, Self::Unsigned | Self::InvalidParents)
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShaMismatch => f.write_str("sha_mismatch"),
            Self::InvalidParents => f.write_str("invalid_parents"),
            Self::Outdated(sha) => write!(f, "outdated:{sha}"),
            Self::MultiCommit(sha) => write!(f, "multi_commit:{sha}"),
            Self::Unsigned => f.write_str("unsigned"),
        }
    }
}

/// Outcome of verifying a PR commit's SHA, parent linearity, and SSH signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyResult {
    Ok,
    Rejected { reason: SkipReason, message: String },
}

/// Inputs required to fetch and verify a PR head commit.
#[derive(Debug, Clone, Copy)]
pub struct VerifyRequest<'a> {
    pub repo: &'a str,
    pub pr_num: u64,
    pub head_sha: &'a str,
    pub main_sha: &'a str,
    pub allowed_signers: &'a Path,
    pub token: &'a str,
    pub clone_url: Option<&'a str>,
}

/// Return up to the first 12 Unicode scalar values of a SHA string without panicking.
#[must_use]
pub fn short_sha(sha: &str) -> &str {
    let end = sha.char_indices().nth(12).map_or(sha.len(), |(idx, _)| idx);
    &sha[..end]
}

/// Extract parent commit SHAs from the header of `git cat-file -p <commit>`.
#[must_use]
pub fn parse_commit_parents(raw_commit: &str) -> Vec<&str> {
    let header = raw_commit
        .split_once("\n\n")
        .map_or(raw_commit, |(head, _)| head);
    header
        .lines()
        .filter_map(|line| line.strip_prefix("parent ")?.split_whitespace().next())
        .collect()
}

/// Fetch a GitHub App installation token via `github-app-token`.
///
/// Returns `Ok(None)` when credentials are not yet present.
///
/// # Errors
/// Returns [`GitError`] if spawning `github-app-token` fails, it exits non-zero,
/// or its stdout is not valid UTF-8.
pub fn fetch_app_token(
    github_app_dir: &Path,
    app_id: Option<&str>,
    installation_id: Option<&str>,
    private_key: Option<&str>,
) -> Result<Option<String>, GitError> {
    let mut cmd = Command::new("github-app-token");
    cmd.args(["token", "--optional", "--config-dir"])
        .arg(github_app_dir);
    for (flag, value) in [
        ("--app-id", app_id),
        ("--installation-id", installation_id),
        ("--private-key", private_key),
    ] {
        if let Some(v) = value.filter(|s| !s.is_empty()) {
            cmd.args([flag, v]);
        }
    }
    cmd.stdin(Stdio::null());

    let stdout = run_checked(&mut cmd, "github-app-token", "github-app-token failed")?;
    let token = stdout.trim();
    Ok((!token.is_empty()).then(|| token.to_owned()))
}

fn git_command(token: &str, use_github_auth: bool) -> Command {
    let mut cmd = Command::new("git");
    cmd.stdin(Stdio::null())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    if use_github_auth {
        let basic = STANDARD.encode(format!("x-access-token:{token}"));
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {basic}"),
            );
    }
    cmd
}

fn run_output(cmd: &mut Command, label: &str) -> Result<Output, GitError> {
    cmd.output().map_err(|source| GitError::Spawn {
        cmd: label.to_owned(),
        source,
    })
}

fn run_checked(cmd: &mut Command, label: &str, fail_context: &str) -> Result<String, GitError> {
    let output = run_output(cmd, label)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr
        };
        return Err(GitError::CommandFailed {
            context: fail_context.to_owned(),
            detail,
        });
    }
    String::from_utf8(output.stdout).map_err(|source| GitError::InvalidUtf8 {
        context: format!("{label} stdout was not UTF-8"),
        source,
    })
}

/// Fetch a PR head into a temporary bare repo and verify SHA, linearity, and SSH signature.
///
/// # Errors
/// Returns [`GitError`] if temporary directory creation or required git subprocesses fail.
pub fn verify_pr_commit(req: &VerifyRequest<'_>) -> Result<VerifyResult, GitError> {
    let use_github_auth = req.clone_url.is_none();
    let remote_url = req.clone_url.map_or_else(
        || format!("https://github.com/{}.git", req.repo),
        str::to_owned,
    );
    let tmp_dir = tempfile::Builder::new()
        .prefix("hydra-auto-merge-")
        .tempdir()
        .map_err(|source| GitError::TempDir { source })?;
    let repo_dir = tmp_dir.path().join("repo.git");
    let git_in_repo = || {
        let mut cmd = git_command(req.token, use_github_auth);
        cmd.arg("-C").arg(&repo_dir);
        cmd
    };
    let pr_num = req.pr_num;

    run_checked(
        git_command(req.token, use_github_auth)
            .args(["init", "--bare", "-q"])
            .arg(&repo_dir),
        "git init",
        "git init --bare failed",
    )?;
    run_checked(
        git_in_repo().args([
            "fetch",
            "-q",
            "--depth=1",
            "--filter=blob:none",
            "--no-tags",
            &remote_url,
            &format!("refs/pull/{pr_num}/head"),
        ]),
        "git fetch",
        &format!("git fetch failed for PR #{pr_num}"),
    )?;
    let fetched_sha = run_checked(
        git_in_repo().args(["rev-parse", "FETCH_HEAD"]),
        "git rev-parse",
        &format!("git rev-parse FETCH_HEAD failed for PR #{pr_num}"),
    )?;
    let fetched_sha = fetched_sha.trim();
    if fetched_sha != req.head_sha {
        return Ok(VerifyResult::Rejected {
            reason: SkipReason::ShaMismatch,
            message: format!(
                "PR #{pr_num}: FETCH_HEAD {} != expected {}",
                short_sha(fetched_sha),
                short_sha(req.head_sha)
            ),
        });
    }

    let raw_commit = run_checked(
        git_in_repo().args(["cat-file", "-p", req.head_sha]),
        "git cat-file",
        &format!("git cat-file -p failed for PR #{pr_num}"),
    )?;
    if let Some(rejected) = check_commit_parents(req, &raw_commit) {
        return Ok(rejected);
    }

    let mut allowed_signers_arg = OsString::from("gpg.ssh.allowedSignersFile=");
    allowed_signers_arg.push(req.allowed_signers);
    let verify = run_output(
        git_in_repo()
            .args(["-c", "gpg.format=ssh", "-c"])
            .arg(&allowed_signers_arg)
            .args(["verify-commit", req.head_sha]),
        "git verify-commit",
    )?;
    if !verify.status.success() {
        return Ok(VerifyResult::Rejected {
            reason: SkipReason::Unsigned,
            message: format!(
                "PR #{pr_num} ({}): commit is unsigned or not signed by an allowed key; skipping",
                short_sha(req.head_sha)
            ),
        });
    }

    Ok(VerifyResult::Ok)
}

fn check_commit_parents(req: &VerifyRequest<'_>, raw_commit: &str) -> Option<VerifyResult> {
    let parents = parse_commit_parents(raw_commit);
    if parents.len() != 1 {
        return Some(VerifyResult::Rejected {
            reason: SkipReason::InvalidParents,
            message: format!(
                "PR #{} ({}): expected 1 parent, found {}",
                req.pr_num,
                short_sha(req.head_sha),
                parents.len()
            ),
        });
    }
    if parents[0] != req.main_sha {
        return Some(VerifyResult::Rejected {
            reason: SkipReason::Outdated(req.main_sha.to_owned()),
            message: format!(
                "PR #{} ({}): parent {} != base {}; rebase & re-sign required",
                req.pr_num,
                short_sha(req.head_sha),
                short_sha(parents[0]),
                short_sha(req.main_sha)
            ),
        });
    }
    None
}
