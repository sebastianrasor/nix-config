//! Poll cycle state machine and fast-forward merge logic.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use secrecy::SecretString;

use crate::git::{SkipReason, VerifyRequest, short_sha};
use crate::github::{CommitStatus, FastForwardOutcome, GitHubClient, PullSummary, PullsPage};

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

/// Stateful poll loop orchestrator for fast-forwarding signed single-commit PRs.
pub struct AutoMerger<V> {
    config: MergeConfig,
    client: GitHubClient,
    verifier: V,
    cached_pulls: Vec<PullSummary>,
    pulls_etag: Option<String>,
    skipped: BTreeMap<u64, (String, SkipReason)>,
    phase: WatchPhase,
}

impl<V> fmt::Debug for AutoMerger<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AutoMerger")
            .field("config", &self.config)
            .field("client", &self.client)
            .field("pulls_etag", &self.pulls_etag)
            .field("skipped", &self.skipped)
            .field("phase", &self.phase)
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
            config,
            client,
            verifier,
            cached_pulls: Vec::new(),
            pulls_etag: None,
            skipped: BTreeMap::new(),
            phase: WatchPhase::Initial,
        }
    }

    #[must_use]
    pub fn pulls_etag(&self) -> Option<&str> {
        self.pulls_etag.as_deref()
    }

    #[must_use]
    pub fn skip_reason(&self, pr_num: u64) -> Option<(&str, &SkipReason)> {
        self.skipped
            .get(&pr_num)
            .map(|(sha, reason)| (sha.as_str(), reason))
    }

    #[must_use]
    pub const fn phase(&self) -> WatchPhase {
        self.phase
    }

    /// Execute one poll cycle. Returns the number of PRs fast-forwarded.
    ///
    /// # Errors
    /// Returns an error on GitHub API failures (other than HTTP 422 on PATCH) or verifier errors.
    pub fn run_once(&mut self, token: &SecretString) -> Result<usize> {
        if let PullsPage::Modified { pulls, etag } =
            self.client
                .list_open_pulls(token, &self.config.base, self.pulls_etag.as_deref())?
        {
            let open_nums: BTreeSet<u64> = pulls.iter().map(|pr| pr.number).collect();
            self.cached_pulls = pulls;
            self.pulls_etag = etag;
            self.skipped.retain(|num, _| open_nums.contains(num));
        }

        let pulls = std::mem::take(&mut self.cached_pulls);
        let res = pulls.iter().try_fold(0usize, |merged, pr| {
            Ok(merged + usize::from(self.process_pull(token, pr)?))
        });
        self.cached_pulls = pulls;
        res
    }

    fn is_skipped(&self, pr_num: u64, sha: &str, pred: impl FnOnce(&SkipReason) -> bool) -> bool {
        self.skipped
            .get(&pr_num)
            .is_some_and(|(skip_sha, reason)| skip_sha == sha && pred(reason))
    }

    fn process_pull(&mut self, token: &SecretString, pr: &PullSummary) -> Result<bool> {
        let (pr_num, sha) = (pr.number, pr.head.sha.as_str());
        if !pr.is_open_on(&self.config.base)
            || self.is_skipped(pr_num, sha, SkipReason::is_permanent_for_sha)
        {
            return Ok(false);
        }

        let statuses = self.client.commit_statuses(token, sha)?;
        if !has_required_success(&statuses, &self.config.required_context) {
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
                Ok(true)
            }
            FastForwardOutcome::Rejected(detail) => {
                tracing::warn!(pr = pr_num, sha = short_sha(sha), %detail, "fast-forward rejected");
                Ok(false)
            }
        }
    }

    fn poll_step(
        &mut self,
        fetch_token: impl FnOnce() -> Result<Option<SecretString>>,
    ) -> Result<()> {
        if let Some(token) = fetch_token()? {
            if self.phase != WatchPhase::Watching {
                tracing::info!(
                    repo = %self.client.repo(),
                    base = %self.config.base,
                    interval_secs = self.config.poll_interval.as_secs(),
                    "watching repository"
                );
                self.phase = WatchPhase::Watching;
            }
            let _merged = self.run_once(&token)?;
        } else if self.phase != WatchPhase::WaitingForCreds {
            tracing::info!(dir = %self.config.github_app_dir.display(), "waiting for GitHub App credentials");
            self.phase = WatchPhase::WaitingForCreds;
        }
        Ok(())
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
            let result = self.poll_step(&mut fetch_token);
            if self.config.once {
                return result;
            }
            if let Err(err) = result {
                tracing::error!(error = %format_args!("{err:#}"), "poll error");
            }
            sleep(self.config.poll_interval);
        }
    }
}

fn has_required_success(statuses: &[CommitStatus], required_context: &str) -> bool {
    let mut matching = statuses
        .iter()
        .filter(|item| item.context == required_context)
        .peekable();
    matching.peek().is_some() && matching.all(|item| item.state == "success")
}
