//! Poll cycle state machine and fast-forward merge logic.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::git::{GitError, SkipReason, VerifyRequest, VerifyResult, short_sha};
use crate::github::{ApiError, GitHubApi, encode_query_value, encode_ref_path};

/// Git ref metadata (`ref` name or `sha`) returned by GitHub REST endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct GitRef {
    #[serde(rename = "ref")]
    pub name: Option<String>,
    pub sha: Option<String>,
}

/// Subset of GitHub pull request fields inspected during polling.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct PullRequest {
    pub number: Option<u64>,
    pub state: Option<String>,
    #[serde(default)]
    pub draft: bool,
    pub commits: Option<u64>,
    pub base: Option<GitRef>,
    pub head: Option<GitRef>,
}

impl PullRequest {
    fn base_ref(&self) -> Option<&str> {
        self.base.as_ref()?.name.as_deref()
    }

    fn head_sha(&self) -> Option<&str> {
        self.head.as_ref()?.sha.as_deref()
    }

    fn is_open_on(&self, base: &str) -> bool {
        !self.draft && self.state.as_deref() == Some("open") && self.base_ref() == Some(base)
    }
}

#[derive(Debug, Deserialize)]
struct StatusPayload {
    #[serde(default)]
    statuses: Vec<CommitStatus>,
}

#[derive(Debug, Deserialize)]
struct CommitStatus {
    context: Option<String>,
    state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitRefResponse {
    object: Option<GitRef>,
}

/// Mutable state preserved across poll iterations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollState {
    pub pulls_etag: Option<String>,
    pub cached_pulls: Vec<PullRequest>,
    pub skipped: BTreeMap<u64, (String, SkipReason)>,
    pub waiting_for_creds_logged: bool,
    pub watching_logged: bool,
}

impl PollState {
    /// Construct an empty poll state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Errors returned by a poll iteration.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MergeError {
    #[error(transparent)]
    Api(#[from] ApiError),

    #[error(transparent)]
    Git(#[from] GitError),

    #[error("{0}")]
    Protocol(String),
}

/// Parameters controlling a single [`run_once`] poll cycle.
#[derive(Debug, Clone, Copy)]
pub struct RunConfig<'a> {
    pub repo: &'a str,
    pub base: &'a str,
    pub required_context: &'a str,
    pub allowed_signers: &'a Path,
}

/// Parameters controlling [`run_loop`].
#[derive(Debug, Clone)]
pub struct LoopConfig {
    pub repo: String,
    pub base: String,
    pub required_context: String,
    pub allowed_signers: PathBuf,
    pub poll_interval: u64,
    pub github_app_dir: PathBuf,
    pub once: bool,
}

fn decode_body<T: DeserializeOwned>(body: Option<Value>) -> Option<T> {
    serde_json::from_value(body?).ok()
}

fn has_required_success(body: Option<Value>, required_context: &str) -> bool {
    let Some(payload) = decode_body::<StatusPayload>(body) else {
        return false;
    };

    let mut matched = false;
    for item in payload.statuses {
        if item.context.as_deref() != Some(required_context) {
            continue;
        }
        matched = true;
        if item.state.as_deref() != Some("success") {
            return false;
        }
    }
    matched
}

fn refresh_pulls<C: GitHubApi>(
    client: &C,
    state: &mut PollState,
    config: &RunConfig<'_>,
) -> Result<(), MergeError> {
    let encoded_base = encode_query_value(config.base);
    let pulls_path = format!(
        "/repos/{}/pulls?state=open&base={encoded_base}&per_page=100",
        config.repo
    );
    let pulls_resp = client.request("GET", &pulls_path, None, state.pulls_etag.as_deref())?;
    match pulls_resp.status {
        200 => {
            let payload: Vec<PullRequest> = decode_body(pulls_resp.body)
                .ok_or_else(|| MergeError::Protocol("Unexpected /pulls payload type".to_owned()))?;
            let open_nums: BTreeSet<u64> = payload.iter().filter_map(|pr| pr.number).collect();
            state.cached_pulls = payload;
            state.pulls_etag = pulls_resp.headers.get("etag").cloned();
            state.skipped.retain(|num, _| open_nums.contains(num));
            Ok(())
        }
        304 => Ok(()),
        status => Err(MergeError::Protocol(format!(
            "Unexpected HTTP status {status} from /pulls"
        ))),
    }
}

fn patch_fast_forward<C: GitHubApi, L: FnMut(&str)>(
    client: &C,
    pulls_etag: &mut Option<String>,
    skipped: &mut BTreeMap<u64, (String, SkipReason)>,
    config: &RunConfig<'_>,
    pr_num: u64,
    sha: &str,
    log: &mut L,
) -> Result<bool, MergeError> {
    let ref_path = encode_ref_path(config.base);
    let patch_path = format!("/repos/{}/git/refs/heads/{ref_path}", config.repo);
    let patch_body = json!({ "sha": sha, "force": false });
    if let Err(err) = client.request("PATCH", &patch_path, Some(&patch_body), None) {
        if err.http_status() == Some(422) {
            log(&format!(
                "Warning: fast-forward rejected for PR #{pr_num} ({}): {err}",
                short_sha(sha)
            ));
            *pulls_etag = None;
            return Ok(false);
        }
        return Err(MergeError::Api(err));
    }

    log(&format!(
        "Fast-forwarded {} {} to {} for PR #{pr_num}",
        config.repo,
        config.base,
        short_sha(sha)
    ));
    *pulls_etag = None;
    skipped.remove(&pr_num);
    Ok(true)
}

fn process_pull<C, V, L>(
    client: &C,
    pr: &PullRequest,
    pulls_etag: &mut Option<String>,
    skipped: &mut BTreeMap<u64, (String, SkipReason)>,
    config: &RunConfig<'_>,
    verifier: &mut V,
    log: &mut L,
) -> Result<bool, MergeError>
where
    C: GitHubApi,
    V: FnMut(&VerifyRequest<'_>) -> Result<VerifyResult, GitError>,
    L: FnMut(&str),
{
    let (Some(pr_num), Some(sha)) = (pr.number, pr.head_sha()) else {
        return Ok(false);
    };
    if !pr.is_open_on(config.base) {
        return Ok(false);
    }

    let cached_skip = skipped.get(&pr_num);
    if cached_skip
        .is_some_and(|(skip_sha, reason)| skip_sha == sha && reason.is_permanent_for_sha())
    {
        return Ok(false);
    }
    let cached_skip = cached_skip.cloned();
    let same_skip = |target: &SkipReason| {
        cached_skip
            .as_ref()
            .is_some_and(|(skip_sha, reason)| skip_sha == sha && reason == target)
    };

    let status_path = format!("/repos/{}/commits/{sha}/status", config.repo);
    let status_resp = client.request("GET", &status_path, None, None)?;
    if !has_required_success(status_resp.body, config.required_context) {
        return Ok(false);
    }

    let pr_path = format!("/repos/{}/pulls/{pr_num}", config.repo);
    let full_pr_resp = client.request("GET", &pr_path, None, None)?;
    let Some(full_pr) = decode_body::<PullRequest>(full_pr_resp.body) else {
        return Ok(false);
    };
    if !full_pr.is_open_on(config.base) || full_pr.head_sha() != Some(sha) {
        return Ok(false);
    }

    let ref_path = encode_ref_path(config.base);
    let get_ref_path = format!("/repos/{}/git/ref/heads/{ref_path}", config.repo);
    let ref_resp = client.request("GET", &get_ref_path, None, None)?;
    let main_sha = decode_body::<GitRefResponse>(ref_resp.body)
        .and_then(|r| r.object?.sha)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MergeError::Protocol(format!("Could not resolve HEAD SHA for {}", config.base))
        })?;

    if full_pr.commits != Some(1) {
        let multi_reason = SkipReason::MultiCommit(main_sha);
        if !same_skip(&multi_reason) {
            let found = full_pr
                .commits
                .map_or_else(|| "None".to_owned(), |n| n.to_string());
            log(&format!(
                "PR #{pr_num} ({}): expected 1 commit, found {found}; skipping",
                short_sha(sha),
            ));
        }
        skipped.insert(pr_num, (sha.to_owned(), multi_reason));
        return Ok(false);
    }

    if same_skip(&SkipReason::Outdated(main_sha.clone())) {
        return Ok(false);
    }

    let verify_req = VerifyRequest {
        repo: config.repo,
        pr_num,
        head_sha: sha,
        main_sha: &main_sha,
        allowed_signers: config.allowed_signers,
        token: client.token(),
        clone_url: None,
    };
    if let VerifyResult::Rejected { reason, message } = verifier(&verify_req)? {
        log(&message);
        skipped.insert(pr_num, (sha.to_owned(), reason));
        return Ok(false);
    }

    patch_fast_forward(client, pulls_etag, skipped, config, pr_num, sha, log)
}

/// Execute one poll cycle. Returns the number of PRs fast-forwarded.
///
/// # Errors
/// Returns [`MergeError`] on GitHub API failures (other than HTTP 422 on PATCH),
/// unexpected response shapes, or git verification errors.
pub fn run_once<C, V, L>(
    client: &C,
    state: &mut PollState,
    config: &RunConfig<'_>,
    mut verifier: V,
    mut log: L,
) -> Result<usize, MergeError>
where
    C: GitHubApi,
    V: FnMut(&VerifyRequest<'_>) -> Result<VerifyResult, GitError>,
    L: FnMut(&str),
{
    refresh_pulls(client, state, config)?;
    let mut merged = 0;

    for pr in &state.cached_pulls {
        if process_pull(
            client,
            pr,
            &mut state.pulls_etag,
            &mut state.skipped,
            config,
            &mut verifier,
            &mut log,
        )? {
            merged += 1;
        }
    }

    Ok(merged)
}

/// Run the continuous (or `--once`) polling loop with injectable I/O hooks.
pub fn run_loop<F, R, O, E, S>(
    config: &LoopConfig,
    state: &mut PollState,
    mut fetch_token: F,
    mut run_poll: R,
    mut log_stdout: O,
    mut log_stderr: E,
    mut sleep: S,
) where
    F: FnMut() -> Result<Option<String>, GitError>,
    R: FnMut(&str, &mut PollState, &RunConfig<'_>) -> Result<usize, MergeError>,
    O: FnMut(&str),
    E: FnMut(&str),
    S: FnMut(Duration),
{
    let run_config = RunConfig {
        repo: &config.repo,
        base: &config.base,
        required_context: &config.required_context,
        allowed_signers: &config.allowed_signers,
    };

    loop {
        let result: Result<(), MergeError> = (|| {
            let token = fetch_token()?;
            if let Some(token) = token {
                state.waiting_for_creds_logged = false;
                if !state.watching_logged {
                    log_stdout(&format!(
                        "Watching {} (base={}, interval={}s)",
                        config.repo, config.base, config.poll_interval
                    ));
                    state.watching_logged = true;
                }
                let _merged = run_poll(&token, state, &run_config)?;
            } else {
                state.watching_logged = false;
                if !state.waiting_for_creds_logged {
                    log_stdout(&format!(
                        "Waiting for GitHub App credentials in {}",
                        config.github_app_dir.display()
                    ));
                    state.waiting_for_creds_logged = true;
                }
            }
            Ok(())
        })();

        if let Err(err) = result {
            log_stderr(&format!("hydra-auto-merge: poll error: {err}"));
        }

        if config.once {
            break;
        }
        sleep(Duration::from_secs(config.poll_interval));
    }
}
