//! Poll cycle state machine and fast-forward merge logic.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Error, Result};
use secrecy::SecretString;

use crate::git::{SkipReason, VerifyRequest, short_sha};
use crate::github::{
    CommitStatus, FastForwardOutcome, GitHubClient, MAX_BACKOFF, PullSummary, PullsPage,
    RateLimited, StatusesPage,
};

struct CachedStatus {
    sha: String,
    etag: String,
    statuses: Vec<CommitStatus>,
}

/// Current credential/watch phase used to log state transitions once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WatchPhase {
    #[default]
    Initial,
    WaitingForCreds,
    Watching,
}

/// Configuration controlling polling and fast-forward eligibility.
#[derive(Debug, Clone)]
pub struct MergeConfig {
    pub base: String,
    pub required_context: String,
    pub poll_interval: Duration,
    pub github_app_dir: PathBuf,
    pub once: bool,
}

struct MergerState<V> {
    config: MergeConfig,
    client: GitHubClient,
    verifier: V,
    pulls_etag: Option<String>,
    skipped: BTreeMap<u64, (String, SkipReason)>,
    status_cache: BTreeMap<u64, CachedStatus>,
    phase: WatchPhase,
    consecutive_failures: u32,
}

/// Stateful poll loop orchestrator for fast-forwarding signed single-commit PRs.
pub struct AutoMerger<V> {
    cached_pulls: Vec<PullSummary>,
    state: MergerState<V>,
}

impl<V> fmt::Debug for AutoMerger<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoMerger")
            .field("config", &self.state.config)
            .field("client", &self.state.client)
            .field("pulls_etag", &self.state.pulls_etag)
            .field("skipped", &self.state.skipped)
            .field("phase", &self.state.phase)
            .finish_non_exhaustive()
    }
}

impl<V> AutoMerger<V>
where
    V: FnMut(&VerifyRequest<'_>) -> Result<Option<SkipReason>>,
{
    #[must_use]
    pub const fn new(config: MergeConfig, client: GitHubClient, verifier: V) -> Self {
        Self {
            cached_pulls: Vec::new(),
            state: MergerState {
                config,
                client,
                verifier,
                pulls_etag: None,
                skipped: BTreeMap::new(),
                status_cache: BTreeMap::new(),
                phase: WatchPhase::Initial,
                consecutive_failures: 0,
            },
        }
    }

    #[must_use]
    pub fn pulls_etag(&self) -> Option<&str> {
        self.state.pulls_etag.as_deref()
    }

    #[must_use]
    pub fn skip_reason(&self, pr_num: u64) -> Option<(&str, &SkipReason)> {
        self.state
            .skipped
            .get(&pr_num)
            .map(|(sha, reason)| (sha.as_str(), reason))
    }

    #[must_use]
    pub const fn phase(&self) -> WatchPhase {
        self.state.phase
    }

    /// Execute one poll cycle. Returns the number of PRs fast-forwarded.
    ///
    /// Individual PR processing errors are logged and isolated so one failing PR
    /// does not block the remaining open PRs.
    ///
    /// # Errors
    /// Returns an error if listing open pull requests fails.
    pub fn run_once(&mut self, token: &SecretString) -> Result<usize> {
        let (merged, _) = self.run_once_inner(token)?;
        Ok(merged)
    }

    fn run_once_inner(&mut self, token: &SecretString) -> Result<(usize, Option<Error>)> {
        if let PullsPage::Modified { pulls, etag } = self.state.client.list_open_pulls(
            token,
            &self.state.config.base,
            self.state.pulls_etag.as_deref(),
        )? {
            let open_nums: BTreeSet<u64> = pulls.iter().map(|pr| pr.number).collect();
            self.cached_pulls = pulls;
            self.state.pulls_etag = etag;
            self.state.skipped.retain(|num, _| open_nums.contains(num));
            self.state
                .status_cache
                .retain(|num, _| open_nums.contains(num));
        }

        let mut merged = 0usize;
        let mut first_err: Option<Error> = None;
        for pr in &self.cached_pulls {
            match self.state.process_pull(token, pr) {
                Ok(did_merge) => merged += usize::from(did_merge),
                Err(err) => {
                    let rate_limited = err.downcast_ref::<RateLimited>().is_some();
                    tracing::error!(
                        pr = pr.number,
                        sha = short_sha(&pr.head.sha),
                        error = %format_args!("{err:#}"),
                        "failed to process PR"
                    );
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    if rate_limited {
                        break;
                    }
                }
            }
        }
        Ok((merged, first_err))
    }

    fn poll_step(
        &mut self,
        fetch_token: impl FnOnce() -> Result<Option<SecretString>>,
    ) -> (Result<()>, Option<Error>) {
        let token = match fetch_token() {
            Ok(Some(token)) => token,
            Ok(None) => {
                if self.state.phase != WatchPhase::WaitingForCreds {
                    tracing::info!(
                        dir = %self.state.config.github_app_dir.display(),
                        "waiting for GitHub App credentials"
                    );
                    self.state.phase = WatchPhase::WaitingForCreds;
                }
                return (Ok(()), None);
            }
            Err(err) => return (Err(err), None),
        };
        if self.state.phase != WatchPhase::Watching {
            tracing::info!(
                repo = %self.state.client.repo(),
                base = %self.state.config.base,
                interval_secs = self.state.config.poll_interval.as_secs(),
                "watching repository"
            );
            self.state.phase = WatchPhase::Watching;
        }
        match self.run_once_inner(&token) {
            Ok((_merged, Some(pr_err))) if self.state.config.once => (Err(pr_err), None),
            Ok((_merged, pr_err)) => (Ok(()), pr_err),
            Err(err) => (Err(err), None),
        }
    }

    /// Run the continuous (or `--once`) polling loop.
    ///
    /// # Errors
    /// Returns an error when `config.once` is `true` and the poll iteration fails.
    pub fn run_loop(
        &mut self,
        mut fetch_token: impl FnMut() -> Result<Option<SecretString>>,
        mut sleep: impl FnMut(Duration),
    ) -> Result<()> {
        loop {
            let (result, pr_err) = self.poll_step(&mut fetch_token);
            if self.state.config.once {
                return result;
            }
            let delay = match (&result, pr_err.as_ref()) {
                (Err(err), _) => {
                    tracing::error!(error = %format_args!("{err:#}"), "poll error");
                    self.state.consecutive_failures =
                        self.state.consecutive_failures.saturating_add(1);
                    backoff_delay(
                        self.state.config.poll_interval,
                        self.state.consecutive_failures,
                        Some(err),
                    )
                }
                (Ok(()), Some(err)) => {
                    self.state.consecutive_failures =
                        self.state.consecutive_failures.saturating_add(1);
                    backoff_delay(
                        self.state.config.poll_interval,
                        self.state.consecutive_failures,
                        Some(err),
                    )
                }
                (Ok(()), None) => {
                    self.state.consecutive_failures = 0;
                    self.state.config.poll_interval
                }
            };
            sleep(delay);
        }
    }
}

impl<V> MergerState<V>
where
    V: FnMut(&VerifyRequest<'_>) -> Result<Option<SkipReason>>,
{
    fn is_skipped(&self, pr_num: u64, sha: &str, pred: impl FnOnce(&SkipReason) -> bool) -> bool {
        self.skipped
            .get(&pr_num)
            .is_some_and(|(skip_sha, reason)| skip_sha == sha && pred(reason))
    }

    fn fetch_statuses(&mut self, token: &SecretString, pr_num: u64, sha: &str) -> Result<bool> {
        let cached_etag = self
            .status_cache
            .get(&pr_num)
            .filter(|entry| entry.sha == sha)
            .map(|entry| entry.etag.as_str());
        match self
            .client
            .commit_statuses_cached(token, sha, cached_etag)?
        {
            StatusesPage::NotModified => Ok(self
                .status_cache
                .get(&pr_num)
                .filter(|entry| entry.sha == sha)
                .is_some_and(|entry| {
                    has_required_success(&entry.statuses, &self.config.required_context)
                })),
            StatusesPage::Modified { statuses, etag } => {
                let ok = has_required_success(&statuses, &self.config.required_context);
                if let Some(etag) = etag {
                    self.status_cache.insert(
                        pr_num,
                        CachedStatus {
                            sha: sha.to_owned(),
                            etag,
                            statuses,
                        },
                    );
                } else {
                    self.status_cache.remove(&pr_num);
                }
                Ok(ok)
            }
        }
    }

    fn process_pull(&mut self, token: &SecretString, pr: &PullSummary) -> Result<bool> {
        let (pr_num, sha) = (pr.number, pr.head.sha.as_str());
        if !pr.is_open_on(&self.config.base)
            || self.is_skipped(pr_num, sha, SkipReason::is_permanent_for_sha)
        {
            return Ok(false);
        }

        if !self.fetch_statuses(token, pr_num, sha)? {
            return Ok(false);
        }

        let full_pr = self.client.get_pull(token, pr_num)?;
        if !full_pr.summary.is_open_on(&self.config.base) || full_pr.summary.head.sha != sha {
            return Ok(false);
        }

        let main_sha = self.client.get_head_sha(token, &self.config.base)?;
        if full_pr.commits != 1 {
            if !self.is_skipped(
                pr_num,
                sha,
                |r| matches!(r, SkipReason::MultiCommit(s) if s == main_sha.as_str()),
            ) {
                tracing::info!(
                    pr = pr_num,
                    sha = short_sha(sha),
                    commits = full_pr.commits,
                    "expected 1 commit; skipping"
                );
            }
            self.skipped
                .insert(pr_num, (sha.to_owned(), SkipReason::MultiCommit(main_sha)));
            return Ok(false);
        }

        if self.is_skipped(
            pr_num,
            sha,
            |r| matches!(r, SkipReason::Outdated(s) if s == main_sha.as_str()),
        ) {
            return Ok(false);
        }

        let req = VerifyRequest {
            repo: self.client.repo(),
            pr_num,
            head_sha: sha,
            main_sha: &main_sha,
            token,
        };
        if let Some(reason) = (self.verifier)(&req)? {
            tracing::info!(pr = pr_num, sha = short_sha(sha), ?reason, "skipping PR");
            self.skipped.insert(pr_num, (sha.to_owned(), reason));
            return Ok(false);
        }

        let outcome = self
            .client
            .fast_forward_ref(token, &self.config.base, sha)?;
        self.pulls_etag = None;
        match outcome {
            FastForwardOutcome::Updated => {
                tracing::info!(repo = %self.client.repo(), base = %self.config.base, sha = short_sha(sha), pr = pr_num, "fast-forwarded PR");
                self.skipped.remove(&pr_num);
                self.status_cache.remove(&pr_num);
                Ok(true)
            }
            FastForwardOutcome::Rejected(detail) => {
                tracing::warn!(pr = pr_num, sha = short_sha(sha), %detail, "fast-forward rejected");
                Ok(false)
            }
        }
    }
}

fn backoff_delay(base: Duration, failures: u32, err: Option<&Error>) -> Duration {
    if let Some(rl) = err.and_then(|e| e.downcast_ref::<RateLimited>()) {
        return rl.retry_after.max(base).min(MAX_BACKOFF);
    }
    let exp = failures.saturating_sub(1).min(4);
    base.saturating_mul(1u32 << exp).min(MAX_BACKOFF)
}

fn has_required_success(statuses: &[CommitStatus], required_context: &str) -> bool {
    let mut matching = statuses
        .iter()
        .filter(|item| item.context == required_context)
        .peekable();
    matching.peek().is_some() && matching.all(|item| item.state == "success")
}
