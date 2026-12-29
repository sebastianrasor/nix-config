//! Pooled Jujutsu workspace leasing for concurrent Antigravity sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use directories::BaseDirs;
use fs_err::{self as fs, File, OpenOptions};
use nutype::nutype;
use serde::{Deserialize, Deserializer, Serialize};
use tempfile::NamedTempFile;

pub const DEFAULT_WORKSPACE_ROOT: &str = "/var/lib/antigravity/home/workspace";
/// Default idle timeout before a *clean* leased slot may be reclaimed (30 min).
pub const DEFAULT_STALE_TIMEOUT: Duration = Duration::from_mins(30);

/// First `f64` value unrepresentable by `u64` (`2^64`, exact in IEEE-754).
const U64_UPPER_BOUND_F64: f64 = 18_446_744_073_709_551_616.0_f64;

/// Structured error returned by workspace pool operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PoolError {
    #[error("not a canonical jj repository: {}", .0.display())]
    NotCanonicalRepo(PathBuf),
    #[error(
        "no active lease for repository {repo} (conversation {conv}); run `agy-ws claim {repo}` first"
    )]
    NoActiveLease {
        repo: RepoName,
        conv: ConversationId,
    },
    #[error("{}", format_release_refusal(.path, *.state))]
    DirtyWorkspace {
        path: PathBuf,
        state: WorkspaceState,
    },
    #[error("exhausted slot numbers for repository {0}")]
    SlotsExhausted(RepoName),
    #[error("jj command `{args}` failed: {detail}")]
    JjCommandFailed { args: String, detail: String },
    #[error("failed to execute jj: {0}")]
    JjSpawn(#[source] io::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

fn format_release_refusal(path: &Path, state: WorkspaceState) -> String {
    match state {
        WorkspaceState::Broken => format!(
            "refusing to release broken workspace {} (state=broken; run `jj workspace update-stale` if stale, or pass --force)",
            path.display()
        ),
        WorkspaceState::Clean | WorkspaceState::Dirty => format!(
            "refusing to release dirty workspace {} (state={state}); park @ on main@origin (`jj --no-pager new main@origin`) first or pass --force",
            path.display()
        ),
    }
}

/// Error returned when parsing an invalid [`RepoName`] or [`ConversationId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} {value:?}: must be non-empty ASCII [A-Za-z0-9._-] without leading '.'")]
pub struct InvalidIdentifierError {
    kind: &'static str,
    value: String,
}

fn validate_identifier(kind: &'static str, s: &str) -> Result<(), InvalidIdentifierError> {
    if !s.is_empty()
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Ok(())
    } else {
        Err(InvalidIdentifierError {
            kind,
            value: s.to_owned(),
        })
    }
}

fn validate_repo_name(s: &str) -> Result<(), InvalidIdentifierError> {
    validate_identifier("repository name", s)
}

fn validate_conversation_id(s: &str) -> Result<(), InvalidIdentifierError> {
    validate_identifier("conversation id", s)
}

/// Validated canonical repository directory name (single non-hidden identifier segment).
#[nutype(
    validate(with = validate_repo_name, error = InvalidIdentifierError),
    derive(
        Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Display,
        AsRef, Borrow, FromStr, TryFrom, Into, Serialize, Deserialize,
    ),
)]
pub struct RepoName(String);

impl RepoName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

impl AsRef<Path> for RepoName {
    fn as_ref(&self) -> &Path {
        self.as_str().as_ref()
    }
}

/// Validated Antigravity conversation identifier safe for use as a filename segment.
#[nutype(
    sanitize(trim),
    validate(with = validate_conversation_id, error = InvalidIdentifierError),
    derive(
        Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Display,
        AsRef, Borrow, FromStr, TryFrom, Into, Serialize, Deserialize,
    ),
)]
pub struct ConversationId(String);

impl ConversationId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// Up to 8 leading characters for compact display.
    #[must_use]
    pub fn short(&self) -> &str {
        let s = self.as_str();
        &s[..s.len().min(8)] // ASCII-only invariant upheld by `validate_identifier`.
    }
}

/// Working-copy state of a pooled `jj` workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceState {
    Clean,
    Dirty,
    Broken,
}

impl fmt::Display for WorkspaceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Broken => "broken",
        })
    }
}

/// Policy controlling when [`WorkspacePool::release`] frees a leased slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseMode {
    IfClean,
    IfParked,
    Force,
}

/// Policy controlling whether operations fetch from `origin` before syncing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FetchPolicy {
    #[default]
    Fetch,
    Skip,
}

/// Outcome of fetching `origin` for a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOutcome {
    Fetched,
    NoRemote,
    Skipped,
}

/// Outcome of fast-forwarding a canonical checkout to its base revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonicalSync {
    Advanced { base: &'static str },
    UpToDate,
    NoBase,
    SkippedDirty,
    SkippedBroken,
}

/// Sync result for a single canonical repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSyncReport {
    pub repo: RepoName,
    pub canonical_path: PathBuf,
    pub fetch: FetchOutcome,
    pub canonical: CanonicalSync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StalePolicy {
    ReadOnly,
    UpdateStale,
}

struct SyncBase {
    rev: &'static str,
    commit_id: String,
}

/// Deserialize a Unix timestamp accepting integer or legacy floating-point seconds.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "f64 is checked to be in [0.0, 2^64) (rejecting NaN/infinity) before truncating"
)]
fn deserialize_unix_secs<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let n = serde_json::Number::deserialize(d)?;
    n.as_u64()
        .or_else(|| {
            n.as_f64()
                .filter(|v| (0.0..U64_UPPER_BOUND_F64).contains(v))
                .map(|v| v.trunc() as u64)
        })
        .ok_or_else(|| serde::de::Error::custom("timestamp must be a finite number in [0, 2^64)"))
}

/// Persisted lease record stored at `<state_dir>/leases/<repo>/slot-<N>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub repo: RepoName,
    pub slot: NonZeroU32,
    pub workspace_name: String,
    pub path: PathBuf,
    pub conversation_id: ConversationId,
    #[serde(deserialize_with = "deserialize_unix_secs")]
    pub claimed_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotStatus {
    pub slot: NonZeroU32,
    pub workspace_name: String,
    pub path: PathBuf,
    pub state: WorkspaceState,
    pub conversation_id: Option<ConversationId>,
    pub claimed_at: Option<u64>,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoStatus {
    pub canonical_path: PathBuf,
    pub slots: Vec<SlotStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolStatusReport {
    pub root: PathBuf,
    pub repos: BTreeMap<RepoName, RepoStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

struct CorruptLease {
    repo: RepoName,
    slot: NonZeroU32,
    error: String,
}

#[derive(Default)]
struct LeaseScan {
    valid: Vec<Lease>,
    corrupt: Vec<CorruptLease>,
    unindexed_errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    root: PathBuf,
    state_dir: PathBuf,
    brain_dir: PathBuf,
    includes_file: PathBuf,
    stale_timeout: Duration,
}

fn resolve_config_path(raw: &Path) -> PathBuf {
    normalize_path(&expand_tilde(raw, &home_dir()))
}

impl Default for PoolConfig {
    fn default() -> Self {
        let home = home_dir();
        let base_dirs = BaseDirs::new();
        let state_base = base_dirs
            .as_ref()
            .and_then(|d| d.state_dir().map(Path::to_path_buf))
            .unwrap_or_else(|| home.join(".local/state"));
        let config_base = base_dirs
            .as_ref()
            .map_or_else(|| home.join(".config"), |d| d.config_dir().to_path_buf());
        Self {
            root: resolve_config_path(Path::new(DEFAULT_WORKSPACE_ROOT)),
            state_dir: resolve_config_path(&state_base.join("agy-ws")),
            brain_dir: resolve_config_path(&home.join(".gemini/antigravity-cli/brain")),
            includes_file: resolve_config_path(&config_base.join("agy-ws/includes.json")),
            stale_timeout: DEFAULT_STALE_TIMEOUT,
        }
    }
}

impl PoolConfig {
    #[must_use]
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = resolve_config_path(&root.into());
        self
    }

    #[must_use]
    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = resolve_config_path(&state_dir.into());
        self
    }

    #[must_use]
    pub fn with_brain_dir(mut self, brain_dir: impl Into<PathBuf>) -> Self {
        self.brain_dir = resolve_config_path(&brain_dir.into());
        self
    }

    #[must_use]
    pub fn with_includes_file(mut self, includes_file: impl Into<PathBuf>) -> Self {
        self.includes_file = resolve_config_path(&includes_file.into());
        self
    }

    #[must_use]
    pub const fn with_stale_timeout(mut self, stale_timeout: Duration) -> Self {
        self.stale_timeout = stale_timeout;
        self
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn worktrees_dir(&self) -> PathBuf {
        self.root.join(".worktrees")
    }

    #[must_use]
    pub fn repo_dir(&self, repo: &RepoName) -> PathBuf {
        self.root.join(repo)
    }

    #[must_use]
    pub fn includes_file(&self) -> &Path {
        &self.includes_file
    }

    #[must_use]
    pub fn conversations_db(&self) -> Option<PathBuf> {
        self.brain_dir
            .parent()
            .map(|p| p.join("conversation_summaries.db"))
    }

    #[must_use]
    pub fn workspace_name(repo: &RepoName, slot: NonZeroU32) -> String {
        format!("agy-{repo}-{slot}")
    }

    #[must_use]
    pub fn lease_file(&self, repo: &RepoName, slot: NonZeroU32) -> PathBuf {
        self.state_dir
            .join("leases")
            .join(repo)
            .join(format!("slot-{slot}.json"))
    }

    #[must_use]
    pub fn seen_dir(&self) -> PathBuf {
        self.state_dir.join("hook-seen")
    }
}

/// Manages pooled Jujutsu workspaces and conversation leases under a [`PoolConfig`].
#[derive(Debug, Clone)]
pub struct WorkspacePool {
    config: PoolConfig,
}

impl WorkspacePool {
    #[must_use]
    pub const fn new(config: PoolConfig) -> Self {
        Self { config }
    }

    #[must_use]
    pub const fn config(&self) -> &PoolConfig {
        &self.config
    }

    /// Return sorted names of canonical `jj` repositories directly under the workspace root.
    #[must_use]
    pub fn discover_repos(&self) -> Vec<RepoName> {
        let mut repos: Vec<RepoName> = dir_entries(self.config.root())
            .filter_map(|e| {
                let repo = RepoName::try_new(e.file_name().into_string().ok()?).ok()?;
                is_canonical_jj_repo(&e.path()).then_some(repo)
            })
            .collect();
        repos.sort();
        repos
    }

    fn scan_leases(&self, repo: Option<&RepoName>) -> LeaseScan {
        let mut scan = LeaseScan::default();
        let leases_root = self.config.state_dir.join("leases");
        let mut repo_dirs: Vec<PathBuf> = match repo {
            Some(r) => vec![leases_root.join(r)],
            None => list_lease_repo_dirs(&leases_root, &mut scan.unindexed_errors),
        };
        repo_dirs.sort();
        for dir in repo_dirs {
            scan_repo_leases_dir(&dir, &mut scan);
        }
        scan
    }

    /// List active readable lease files, optionally scoped to a single repository.
    #[must_use]
    pub fn leases(&self, repo: Option<&RepoName>) -> Vec<Lease> {
        self.scan_leases(repo).valid
    }

    /// List all leases currently owned by `conv_id`.
    #[must_use]
    pub fn leases_for(&self, conv_id: &ConversationId) -> Vec<Lease> {
        self.leases(None)
            .into_iter()
            .filter(|l| &l.conversation_id == conv_id)
            .collect()
    }

    /// Return `true` if `caller` is `holder` itself or a descendant subagent of `holder`
    /// recorded in Antigravity's `conversation_summaries.db`.
    #[must_use]
    pub fn is_conversation_authorized(
        &self,
        holder: &ConversationId,
        caller: &ConversationId,
    ) -> bool {
        if holder == caller {
            return true;
        }
        self.config
            .conversations_db()
            .filter(|db| db.is_file())
            .is_some_and(|db| is_ancestor_conversation(&db, holder, caller))
    }

    /// Return the active lease for `repo` accessible by `conv_id` (direct owner first,
    /// falling back to an ancestor conversation's active lease).
    ///
    /// # Errors
    /// Returns [`PoolError::NoActiveLease`] if neither `conv_id` nor an ancestor holds a lease.
    pub fn active_lease_for(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
    ) -> Result<Lease, PoolError> {
        let leases = self.leases(Some(repo));
        if let Some(exact) = leases.iter().find(|l| &l.conversation_id == conv_id) {
            return Ok(exact.clone());
        }
        if let Some(inherited) = leases
            .into_iter()
            .find(|l| self.is_conversation_authorized(&l.conversation_id, conv_id))
        {
            return Ok(inherited);
        }
        Err(PoolError::NoActiveLease {
            repo: repo.clone(),
            conv: conv_id.clone(),
        })
    }

    /// Claim an isolated `jj` workspace for `(repo, conv_id)` using the current wall clock.
    ///
    /// # Errors
    /// Returns an error if `repo` is not canonical, locking/I/O fails, or `jj` commands fail.
    pub fn claim(&self, repo: &RepoName, conv_id: &ConversationId) -> Result<Lease, PoolError> {
        self.claim_at(repo, conv_id, SystemTime::now())
    }

    /// Deterministic variant of [`Self::claim`] accepting an explicit timestamp.
    ///
    /// # Errors
    /// Returns an error if `repo` is not canonical, locking/I/O fails, or `jj` commands fail.
    pub fn claim_at(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        now: SystemTime,
    ) -> Result<Lease, PoolError> {
        self.claim_with(repo, conv_id, FetchPolicy::Fetch, now)
    }

    /// Claim an isolated `jj` workspace with explicit [`FetchPolicy`] and timestamp.
    ///
    /// When `conv_id` already owns a lease for `repo`, its lease timestamp is refreshed
    /// without fetching or modifying the active slot or canonical checkout.
    ///
    /// # Errors
    /// Returns an error if `repo` is not canonical, locking/I/O fails, or `jj` commands fail.
    pub fn claim_with(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        fetch: FetchPolicy,
        now: SystemTime,
    ) -> Result<Lease, PoolError> {
        self.claim_with_warnings(repo, conv_id, fetch, now)
            .map(|(lease, _warnings)| lease)
    }

    /// Variant of [`Self::claim_with`] that returns non-fatal warnings instead of printing to stderr.
    ///
    /// # Errors
    /// Returns an error if `repo` is not canonical, locking/I/O fails, or `jj` commands fail.
    pub fn claim_with_warnings(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        fetch: FetchPolicy,
        now: SystemTime,
    ) -> Result<(Lease, Vec<String>), PoolError> {
        let now_secs = unix_secs(now);
        let repo_dir = self.config.repo_dir(repo);
        if !is_canonical_jj_repo(&repo_dir) {
            return Err(PoolError::NotCanonicalRepo(repo_dir));
        }

        let lock = acquire_repo_lock(&self.config, repo)?;
        let existing_slots = list_existing_slots(&self.config, repo);
        let (mut leases, corrupt_slots) = self.load_and_gc_leases(repo, &lock)?;
        let mut warnings = Vec::new();

        if let Some(slot) = leases
            .iter()
            .find_map(|(s, l)| (&l.conversation_id == conv_id).then_some(*s))
            && let Some(mut lease) = leases.remove(&slot)
        {
            lease.claimed_at = now_secs;
            atomic_write_json(&self.config.lease_file(repo, slot), &lease)?;
            return Ok((lease, warnings));
        }

        if let Err(err) = fetch_origin(&repo_dir, fetch) {
            warnings.push(format!(
                "failed to fetch origin for {}: {err}",
                repo_dir.display()
            ));
        }
        let sync_base = resolve_sync_base(&repo_dir);
        sync_canonical(&repo_dir, sync_base.as_ref())?;

        for (slot, path) in &existing_slots {
            if corrupt_slots.contains(slot)
                || leases
                    .get(slot)
                    .is_some_and(|l| !self.is_stale(l, now_secs))
                || workspace_state(path, StalePolicy::UpdateStale) != WorkspaceState::Clean
            {
                continue;
            }
            if let Some(base) = &sync_base {
                advance_to_base(path, base)?;
            }
            warnings.extend(remove_result_symlinks(path));
            warnings.extend(sync_worktree_includes(
                &repo_dir,
                path,
                repo,
                self.config.includes_file(),
            ));
            let lease = self.write_lease(repo, *slot, path.clone(), conv_id, now_secs)?;
            return Ok((lease, warnings));
        }

        let used: BTreeSet<NonZeroU32> = existing_slots
            .iter()
            .map(|(n, _)| *n)
            .chain(leases.keys().copied())
            .chain(corrupt_slots.iter().copied())
            .collect();
        let base_rev = sync_base
            .as_ref()
            .map_or_else(|| resolve_base_revset(&repo_dir), |b| b.rev);
        let lease =
            self.create_new_slot(repo, conv_id, now_secs, &repo_dir, &used, base_rev, &lock)?;
        warnings.extend(sync_worktree_includes(
            &repo_dir,
            &lease.path,
            repo,
            self.config.includes_file(),
        ));
        Ok((lease, warnings))
    }

    /// Fetch from `origin` (per `fetch`) and fast-forward clean canonical checkouts.
    ///
    /// # Errors
    /// Returns [`PoolError::NotCanonicalRepo`] if an explicit `repo` is not canonical,
    /// or propagates lock, fetch, and `jj` errors.
    pub fn sync(
        &self,
        repo: Option<&RepoName>,
        fetch: FetchPolicy,
    ) -> Result<Vec<RepoSyncReport>, PoolError> {
        let repos = if let Some(r) = repo {
            let repo_dir = self.config.repo_dir(r);
            if !is_canonical_jj_repo(&repo_dir) {
                return Err(PoolError::NotCanonicalRepo(repo_dir));
            }
            vec![r.clone()]
        } else {
            self.discover_repos()
        };

        let mut reports = Vec::with_capacity(repos.len());
        for rname in repos {
            let repo_dir = self.config.repo_dir(&rname);
            if !is_canonical_jj_repo(&repo_dir) {
                continue;
            }
            let _lock = acquire_repo_lock(&self.config, &rname)?;
            let fetch_outcome = fetch_origin(&repo_dir, fetch)?;
            let sync_base = resolve_sync_base(&repo_dir);
            let canonical = sync_canonical(&repo_dir, sync_base.as_ref())?;
            reports.push(RepoSyncReport {
                repo: rname,
                canonical_path: repo_dir,
                fetch: fetch_outcome,
                canonical,
            });
        }
        Ok(reports)
    }

    /// Release the lease held by `(repo, conv_id)` according to `mode`.
    ///
    /// # Errors
    /// Returns [`PoolError::DirtyWorkspace`] when `mode == ReleaseMode::IfClean` and dirty/broken,
    /// or [`PoolError::Io`] on lock/unlink failure.
    pub fn release(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        mode: ReleaseMode,
    ) -> Result<bool, PoolError> {
        let _lock = acquire_repo_lock(&self.config, repo)?;
        let mut released = false;
        for lease in self.leases(Some(repo)) {
            if &lease.conversation_id != conv_id {
                continue;
            }
            if is_valid_slot_dir(&lease.path) {
                match mode {
                    ReleaseMode::IfParked if !is_workspace_parked(&lease.path) => continue,
                    ReleaseMode::IfClean => {
                        let state = workspace_state(&lease.path, StalePolicy::ReadOnly);
                        if state != WorkspaceState::Clean {
                            return Err(PoolError::DirtyWorkspace {
                                path: lease.path,
                                state,
                            });
                        }
                    }
                    ReleaseMode::IfParked | ReleaseMode::Force => {}
                }
            }
            if let Err(err) = fs::remove_file(self.config.lease_file(repo, lease.slot))
                && err.kind() != io::ErrorKind::NotFound
            {
                return Err(err.into());
            }
            released = true;
        }
        Ok(released)
    }

    /// Auto-release every lease owned by `conv_id` whose `@` is cleanly parked on an immutable parent.
    #[must_use]
    pub fn release_parked_for(&self, conv_id: &ConversationId) -> Vec<Lease> {
        self.leases_for(conv_id)
            .into_iter()
            .filter(|l| {
                self.release(&l.repo, conv_id, ReleaseMode::IfParked)
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Snapshot current pool status using the current wall clock.
    #[must_use]
    pub fn status(&self) -> PoolStatusReport {
        self.status_at(SystemTime::now())
    }

    /// Deterministic variant of [`Self::status`] accepting an explicit timestamp.
    #[must_use]
    pub fn status_at(&self, now: SystemTime) -> PoolStatusReport {
        let now_secs = unix_secs(now);
        let mut all_repos: BTreeSet<RepoName> = self.discover_repos().into_iter().collect();
        let scan = self.scan_leases(None);
        let mut leases_by_repo: BTreeMap<RepoName, BTreeMap<NonZeroU32, Lease>> = BTreeMap::new();
        for lease in scan.valid {
            all_repos.insert(lease.repo.clone());
            leases_by_repo
                .entry(lease.repo.clone())
                .or_default()
                .insert(lease.slot, lease);
        }
        let mut corrupt_by_repo: BTreeMap<RepoName, BTreeMap<NonZeroU32, CorruptLease>> =
            BTreeMap::new();
        for bad in scan.corrupt {
            all_repos.insert(bad.repo.clone());
            corrupt_by_repo
                .entry(bad.repo.clone())
                .or_default()
                .insert(bad.slot, bad);
        }

        let repos = all_repos
            .into_iter()
            .map(|repo| {
                let repo_leases = leases_by_repo.remove(&repo).unwrap_or_default();
                let repo_corrupt = corrupt_by_repo.remove(&repo).unwrap_or_default();
                let existing: BTreeMap<NonZeroU32, PathBuf> =
                    list_existing_slots(&self.config, &repo)
                        .into_iter()
                        .collect();
                let slot_nums: BTreeSet<NonZeroU32> = existing
                    .keys()
                    .chain(repo_leases.keys())
                    .chain(repo_corrupt.keys())
                    .copied()
                    .collect();
                let slots = slot_nums
                    .into_iter()
                    .map(|slot| {
                        let lease = repo_leases.get(&slot);
                        let bad = repo_corrupt.get(&slot);
                        let default_path = self
                            .config
                            .worktrees_dir()
                            .join(&repo)
                            .join(format!("slot-{slot}"));
                        let (path, state, lease_error) = if let Some(corrupt) = bad {
                            (
                                existing.get(&slot).cloned().unwrap_or(default_path),
                                WorkspaceState::Broken,
                                Some(corrupt.error.clone()),
                            )
                        } else if let Some(path) = existing.get(&slot) {
                            (
                                path.clone(),
                                workspace_state(path, StalePolicy::ReadOnly),
                                None,
                            )
                        } else {
                            (
                                lease.map_or(default_path, |l| l.path.clone()),
                                WorkspaceState::Broken,
                                Some("slot directory missing".to_owned()),
                            )
                        };
                        SlotStatus {
                            slot,
                            workspace_name: PoolConfig::workspace_name(&repo, slot),
                            path,
                            state,
                            conversation_id: lease.map(|l| l.conversation_id.clone()),
                            claimed_at: lease.map(|l| l.claimed_at),
                            stale: lease.is_some_and(|l| self.is_stale(l, now_secs)),
                            lease_error,
                        }
                    })
                    .collect();
                let canonical_path = self.config.repo_dir(&repo);
                (
                    repo,
                    RepoStatus {
                        canonical_path,
                        slots,
                    },
                )
            })
            .collect();

        PoolStatusReport {
            root: self.config.root().to_path_buf(),
            repos,
            errors: scan.unindexed_errors,
        }
    }

    /// Forget and remove excess clean, unleased (or stale) slots beyond `keep` per repo,
    /// as well as unleased broken slot directories missing `.jj`.
    ///
    /// # Errors
    /// Returns [`PoolError::NotCanonicalRepo`] for an invalid explicit `repo`,
    /// or propagates lock, `jj workspace forget`, and filesystem errors.
    pub fn prune(&self, repo: Option<&RepoName>, keep: usize) -> Result<Vec<PathBuf>, PoolError> {
        self.prune_at(repo, keep, SystemTime::now())
    }

    /// Deterministic variant of [`Self::prune`] accepting an explicit timestamp.
    ///
    /// # Errors
    /// Returns [`PoolError::NotCanonicalRepo`] for an invalid explicit `repo`,
    /// or propagates lock, `jj workspace forget`, and filesystem errors.
    pub fn prune_at(
        &self,
        repo: Option<&RepoName>,
        keep: usize,
        now: SystemTime,
    ) -> Result<Vec<PathBuf>, PoolError> {
        let now_secs = unix_secs(now);
        let repos = if let Some(r) = repo {
            let repo_dir = self.config.repo_dir(r);
            if !is_canonical_jj_repo(&repo_dir) {
                return Err(PoolError::NotCanonicalRepo(repo_dir));
            }
            vec![r.clone()]
        } else {
            self.discover_repos()
        };
        let mut removed = Vec::new();
        let mut first_err: Option<PoolError> = None;

        for rname in repos {
            let repo_dir = self.config.repo_dir(&rname);
            if !is_canonical_jj_repo(&repo_dir) {
                continue;
            }
            let lock = acquire_repo_lock(&self.config, &rname)?;
            let (leases, corrupt_slots) = self.load_and_gc_leases(&rname, &lock)?;
            let registered = registered_jj_workspaces(&repo_dir);
            let existing = list_existing_slots(&self.config, &rname);
            let mut targets = Vec::new();
            let mut clean_candidates = Vec::new();
            for (slot, path) in existing {
                if corrupt_slots.contains(&slot) {
                    continue;
                }
                if !path.join(".jj").exists() && !leases.contains_key(&slot) {
                    targets.push((slot, path));
                } else if leases.get(&slot).is_none_or(|l| self.is_stale(l, now_secs))
                    && workspace_state(&path, StalePolicy::ReadOnly) == WorkspaceState::Clean
                {
                    clean_candidates.push((slot, path));
                }
            }
            targets.extend(clean_candidates.into_iter().skip(keep));

            for (slot, path) in targets {
                let ws_name = PoolConfig::workspace_name(&rname, slot);
                if registered.contains(&ws_name)
                    && let Err(err) = run_jj_checked(&["workspace", "forget", &ws_name], &repo_dir)
                {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
                match fs::remove_dir_all(&path) {
                    Ok(()) => removed.push(path),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err.into());
                        }
                        continue;
                    }
                }
                if let Err(err) = fs::remove_file(self.config.lease_file(&rname, slot))
                    && err.kind() != io::ErrorKind::NotFound
                    && first_err.is_none()
                {
                    first_err = Some(err.into());
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(removed)
    }

    fn load_and_gc_leases(
        &self,
        repo: &RepoName,
        _lock: &RepoLock,
    ) -> Result<(BTreeMap<NonZeroU32, Lease>, BTreeSet<NonZeroU32>), PoolError> {
        let scan = self.scan_leases(Some(repo));
        if let Some(msg) = scan.unindexed_errors.into_iter().next() {
            return Err(io::Error::other(msg).into());
        }
        let corrupt_slots: BTreeSet<NonZeroU32> =
            scan.corrupt.into_iter().map(|c| c.slot).collect();
        let mut map = BTreeMap::new();
        for lease in scan.valid {
            if is_valid_slot_dir(&lease.path) {
                map.insert(lease.slot, lease);
            } else {
                let _ = fs::remove_file(self.config.lease_file(repo, lease.slot));
            }
        }
        Ok((map, corrupt_slots))
    }

    /// Check `brain_dir` (`antigravity-cli/brain`) and — only when `brain_dir` matches that
    /// layout — sibling `antigravity/brain` (Antigravity IDE) so active IDE sessions are not
    /// reclaimed as stale.
    ///
    /// Staleness is derived purely from `claimed_at` and transcript `mtime`, so a clean slot
    /// idle longer than `stale_timeout` without transcript updates may be reclaimed.
    fn is_stale(&self, lease: &Lease, now_secs: u64) -> bool {
        let rel = ".system_generated/logs/transcript.jsonl";
        let conv = lease.conversation_id.as_str();
        let primary = Some(self.config.brain_dir.join(conv).join(rel));
        let sibling = self
            .config
            .brain_dir
            .ends_with("antigravity-cli/brain")
            .then(|| {
                self.config
                    .brain_dir
                    .parent()
                    .and_then(Path::parent)
                    .map(|g| g.join("antigravity/brain").join(conv).join(rel))
            })
            .flatten();
        let latest = [primary, sibling]
            .into_iter()
            .flatten()
            .filter_map(|p| fs::metadata(p).ok()?.modified().ok())
            .map(unix_secs)
            .fold(lease.claimed_at, u64::max);
        now_secs.saturating_sub(latest) > self.config.stale_timeout.as_secs()
    }

    fn write_lease(
        &self,
        repo: &RepoName,
        slot: NonZeroU32,
        path: PathBuf,
        conv_id: &ConversationId,
        claimed_at: u64,
    ) -> Result<Lease, PoolError> {
        let lease = Lease {
            repo: repo.clone(),
            slot,
            workspace_name: PoolConfig::workspace_name(repo, slot),
            path,
            conversation_id: conv_id.clone(),
            claimed_at,
        };
        atomic_write_json(&self.config.lease_file(repo, slot), &lease)?;
        Ok(lease)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "private internal helper with distinct typed parameters"
    )]
    fn create_new_slot(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        now_secs: u64,
        repo_dir: &Path,
        used: &BTreeSet<NonZeroU32>,
        base_rev: &str,
        _lock: &RepoLock,
    ) -> Result<Lease, PoolError> {
        let registered = registered_jj_workspaces(repo_dir);
        let slot = (1..=u32::MAX)
            .filter_map(NonZeroU32::new)
            .find(|&n| {
                !used.contains(&n) && !registered.contains(&PoolConfig::workspace_name(repo, n))
            })
            .ok_or_else(|| PoolError::SlotsExhausted(repo.clone()))?;
        let ws_name = PoolConfig::workspace_name(repo, slot);
        let path = self
            .config
            .worktrees_dir()
            .join(repo)
            .join(format!("slot-{slot}"));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        run_jj_checked(
            &[
                OsStr::new("workspace"),
                OsStr::new("add"),
                path.as_os_str(),
                OsStr::new("--name"),
                OsStr::new(&ws_name),
                OsStr::new("-r"),
                OsStr::new(base_rev),
            ],
            repo_dir,
        )?;
        self.write_lease(repo, slot, path, conv_id, now_secs)
    }
}

pub(crate) fn home_dir() -> PathBuf {
    env::home_dir().unwrap_or_else(|| PathBuf::from("/var/lib/antigravity/home"))
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(crate) fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => home.to_path_buf(),
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    soft_canonicalize::soft_canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn resolve_path_from(raw: &str, base: &Path, home: &Path) -> PathBuf {
    let expanded = expand_tilde(Path::new(raw), home);
    normalize_path(&if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    })
}

pub(crate) fn parse_slot_dir_name(name: &str) -> Option<NonZeroU32> {
    let rest = name.strip_prefix("slot-")?;
    (!rest.starts_with(['0', '+']))
        .then(|| rest.parse().ok())
        .flatten()
}

fn list_lease_repo_dirs(leases_root: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    let entries = match fs::read_dir(leases_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            errors.push(format!(
                "failed to read leases dir {}: {err}",
                leases_root.display()
            ));
            return Vec::new();
        }
    };
    let mut dirs = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) if e.path().is_dir() => dirs.push(e.path()),
            Ok(_) => {}
            Err(err) => errors.push(format!(
                "failed to read leases entry under {}: {err}",
                leases_root.display()
            )),
        }
    }
    dirs
}

fn parse_lease_file(
    p: &Path,
    dir_repo: Option<&RepoName>,
    file_slot: Option<NonZeroU32>,
) -> Result<Lease, String> {
    let raw =
        fs::read_to_string(p).map_err(|err| format!("unreadable lease {}: {err}", p.display()))?;
    let lease: Lease = serde_json::from_str(&raw)
        .map_err(|err| format!("corrupt lease {}: {err}", p.display()))?;
    if let Some(expected_slot) = file_slot
        && lease.slot != expected_slot
    {
        return Err(format!(
            "lease {} slot mismatch: file={expected_slot} json={}",
            p.display(),
            lease.slot
        ));
    }
    if let Some(expected_repo) = dir_repo
        && &lease.repo != expected_repo
    {
        return Err(format!(
            "lease {} repo mismatch: dir={expected_repo} json={}",
            p.display(),
            lease.repo
        ));
    }
    Ok(lease)
}

fn scan_repo_leases_dir(dir: &Path, scan: &mut LeaseScan) {
    let dir_repo = dir
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|s| RepoName::try_new(s).ok());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            scan.unindexed_errors.push(format!(
                "failed to read repo leases dir {}: {err}",
                dir.display()
            ));
            return;
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => {
                let p = e.path();
                if p.file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|n| n.starts_with("slot-"))
                    && p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                {
                    paths.push(p);
                }
            }
            Err(err) => scan.unindexed_errors.push(format!(
                "failed to read lease entry in {}: {err}",
                dir.display()
            )),
        }
    }
    paths.sort();

    for p in paths {
        let file_slot = p
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(parse_lease_filename);
        match parse_lease_file(&p, dir_repo.as_ref(), file_slot) {
            Ok(lease) => scan.valid.push(lease),
            Err(error) => {
                if let (Some(r), Some(slot)) = (dir_repo.clone(), file_slot) {
                    scan.corrupt.push(CorruptLease {
                        repo: r,
                        slot,
                        error,
                    });
                } else {
                    scan.unindexed_errors.push(error);
                }
            }
        }
    }
}

fn parse_lease_filename(name: &str) -> Option<NonZeroU32> {
    let (stem, ext) = name.rsplit_once('.')?;
    ext.eq_ignore_ascii_case("json")
        .then(|| parse_slot_dir_name(stem))
        .flatten()
}

/// Primary `jj` workspaces store repo data in `.jj/repo/` (dir); secondary ones use a file.
pub(crate) fn is_canonical_jj_repo(path: &Path) -> bool {
    path.is_dir() && path.join(".jj/repo").is_dir()
}

fn is_valid_slot_dir(path: &Path) -> bool {
    path.is_dir() && path.join(".jj").exists()
}

pub(crate) fn dir_entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

pub(crate) fn is_workspace_parked(slot_path: &Path) -> bool {
    jj_at(
        slot_path,
        r#"if(empty && description == "" && parents.all(|p| p.immutable()), "parked", "active")"#,
    )
    .as_deref()
        == Some("parked")
}

pub(crate) fn compact_workspace_status(slot_path: &Path) -> Option<String> {
    jj_at(
        slot_path,
        r#"change_id.short(8) ++ " " ++ if(empty, "(empty)", "(modified)") ++ " " ++ if(description == "", "(no description)", description.first_line())"#,
    )
    .filter(|s| !s.is_empty())
}

struct RepoLock {
    _file: File,
}

fn acquire_repo_lock(config: &PoolConfig, repo: &RepoName) -> Result<RepoLock, PoolError> {
    let lock_path = config
        .state_dir
        .join("locks")
        .join(format!("{}.flock", repo.as_str()));
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    file.lock()?;
    Ok(RepoLock { _file: file })
}

pub(crate) fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), PoolError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|e| io::Error::new(e.kind(), format!("temp file in {}: {e}", parent.display())))?;
    {
        let mut writer = io::BufWriter::new(tmp.as_file_mut());
        serde_json::to_writer_pretty(&mut writer, value)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| {
        io::Error::new(
            e.error.kind(),
            format!("persist {}: {}", path.display(), e.error),
        )
    })?;
    Ok(())
}

fn run_jj<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(
    args: I,
    cwd: &Path,
) -> Result<Output, PoolError> {
    Command::new("jj")
        .arg("--no-pager")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(PoolError::JjSpawn)
}

fn run_jj_checked(args: &[impl AsRef<OsStr>], cwd: &Path) -> Result<Output, PoolError> {
    let out = run_jj(args, cwd)?;
    if out.status.success() {
        return Ok(out);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let detail = if stderr.trim().is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    } else {
        stderr.trim().to_owned()
    };
    let rendered = args
        .iter()
        .map(|s| s.as_ref().to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    Err(PoolError::JjCommandFailed {
        args: rendered,
        detail,
    })
}

fn jj_stdout(args: &[&str], cwd: &Path) -> Option<String> {
    let out = run_jj(args, cwd).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn jj_at(slot_path: &Path, template: &str) -> Option<String> {
    slot_path
        .join(".jj")
        .exists()
        .then(|| jj_stdout(&["log", "-r", "@", "--no-graph", "-T", template], slot_path))?
}

fn workspace_state(slot_path: &Path, stale_policy: StalePolicy) -> WorkspaceState {
    if !slot_path.join(".jj").exists() {
        return WorkspaceState::Broken;
    }
    let query = [
        "log",
        "-r",
        "@",
        "--no-graph",
        "-T",
        r#"if(empty && description == "", "clean", "dirty")"#,
    ];
    let Ok(mut out) = run_jj(query, slot_path) else {
        return WorkspaceState::Broken;
    };
    if !out.status.success()
        && stale_policy == StalePolicy::UpdateStale
        && String::from_utf8_lossy(&out.stderr)
            .to_ascii_lowercase()
            .contains("stale")
        && run_jj(["workspace", "update-stale"], slot_path).is_ok_and(|u| u.status.success())
        && let Ok(retry) = run_jj(query, slot_path)
    {
        out = retry;
    }
    if !out.status.success() {
        WorkspaceState::Broken
    } else if String::from_utf8_lossy(&out.stdout).trim() == "clean" {
        WorkspaceState::Clean
    } else {
        WorkspaceState::Dirty
    }
}

fn list_existing_slots(config: &PoolConfig, repo: &RepoName) -> Vec<(NonZeroU32, PathBuf)> {
    let mut slots: Vec<_> = dir_entries(&config.worktrees_dir().join(repo))
        .filter_map(|e| {
            let path = e.path();
            path.is_dir()
                .then(|| Some((parse_slot_dir_name(e.file_name().to_str()?)?, path)))
                .flatten()
        })
        .collect();
    slots.sort_by_key(|(n, _)| *n);
    slots
}

fn registered_jj_workspaces(repo_dir: &Path) -> BTreeSet<String> {
    jj_stdout(
        &[
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            r#"name ++ "\n""#,
        ],
        repo_dir,
    )
    .map(|s| {
        s.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

fn has_origin_remote(repo_dir: &Path) -> bool {
    jj_stdout(
        &["--ignore-working-copy", "git", "remote", "list"],
        repo_dir,
    )
    .is_some_and(|out| {
        out.lines()
            .filter_map(|line| line.split_whitespace().next())
            .any(|name| name == "origin")
    })
}

fn fetch_origin(repo_dir: &Path, policy: FetchPolicy) -> Result<FetchOutcome, PoolError> {
    if policy == FetchPolicy::Skip {
        return Ok(FetchOutcome::Skipped);
    }
    if !has_origin_remote(repo_dir) {
        return Ok(FetchOutcome::NoRemote);
    }
    run_jj_checked(
        &[
            "--ignore-working-copy",
            "git",
            "fetch",
            "--remote",
            "origin",
        ],
        repo_dir,
    )?;
    Ok(FetchOutcome::Fetched)
}

fn commit_id_for(dir: &Path, rev: &str) -> Option<String> {
    jj_stdout(
        &[
            "--ignore-working-copy",
            "log",
            "-r",
            rev,
            "--no-graph",
            "-T",
            "commit_id",
        ],
        dir,
    )
    .filter(|s| !s.is_empty())
}

fn resolve_base_revset(repo_dir: &Path) -> &'static str {
    let root_id = commit_id_for(repo_dir, "root()");
    ["main@origin", "trunk()", "@-"]
        .into_iter()
        .find(|&rev| {
            commit_id_for(repo_dir, rev).is_some_and(|id| root_id.as_deref() != Some(id.as_str()))
        })
        .unwrap_or("@")
}

/// Resolve the base revision to sync onto, ignoring `trunk()` when it falls back to `root()`.
fn resolve_sync_base(repo_dir: &Path) -> Option<SyncBase> {
    let (rev, commit_id) = ["main@origin", "trunk()"]
        .into_iter()
        .find_map(|rev| commit_id_for(repo_dir, rev).map(|id| (rev, id)))?;
    let root_id = commit_id_for(repo_dir, "root()");
    (root_id.as_deref() != Some(commit_id.as_str())).then_some(SyncBase { rev, commit_id })
}

fn advance_to_base(dir: &Path, base: &SyncBase) -> Result<bool, PoolError> {
    if commit_id_for(dir, "@-").as_deref() == Some(base.commit_id.as_str()) {
        return Ok(false);
    }
    run_jj_checked(&["new", base.rev], dir)?;
    Ok(true)
}

fn sync_canonical(
    repo_dir: &Path,
    sync_base: Option<&SyncBase>,
) -> Result<CanonicalSync, PoolError> {
    match workspace_state(repo_dir, StalePolicy::UpdateStale) {
        WorkspaceState::Dirty => return Ok(CanonicalSync::SkippedDirty),
        WorkspaceState::Broken => return Ok(CanonicalSync::SkippedBroken),
        WorkspaceState::Clean => {}
    }
    let Some(base) = sync_base else {
        return Ok(CanonicalSync::NoBase);
    };
    if advance_to_base(repo_dir, base)? {
        Ok(CanonicalSync::Advanced { base: base.rev })
    } else {
        Ok(CanonicalSync::UpToDate)
    }
}

/// Maximum ancestor hops when checking subagent lineage in `conversation_summaries.db`.
const MAX_ANCESTOR_DEPTH: usize = 8;

/// Return `true` if `holder` is an ancestor of `caller` in Antigravity's `conversation_summaries.db`.
fn is_ancestor_conversation(
    db_path: &Path,
    holder: &ConversationId,
    caller: &ConversationId,
) -> bool {
    // Both IDs are validated by `ConversationId` to strict ASCII `[A-Za-z0-9._-]`.
    let sql = format!(
        "WITH RECURSIVE chain(id, depth) AS (\
           SELECT parent_conversation_id, 1 FROM conversation_summaries \
           WHERE conversation_id = '{caller}' AND parent_conversation_id != '' \
           UNION \
           SELECT s.parent_conversation_id, c.depth + 1 \
           FROM conversation_summaries s JOIN chain c ON s.conversation_id = c.id \
           WHERE c.depth < {MAX_ANCESTOR_DEPTH} AND s.parent_conversation_id != ''\
         ) \
         SELECT 1 FROM chain WHERE id = '{holder}' LIMIT 1;"
    );
    Command::new("sqlite3")
        .args(["-readonly", "-cmd", ".timeout 250"])
        .arg(db_path)
        .arg(sql)
        .output()
        .is_ok_and(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "1")
}

fn safe_relative_include(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    let mut out = PathBuf::new();
    for (idx, comp) in path.components().enumerate() {
        match comp {
            Component::Normal(seg) => {
                if idx == 0 && matches!(seg.to_str(), Some(".git" | ".jj")) {
                    return None;
                }
                out.push(seg);
            }
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn collect_worktree_includes(
    repo_dir: &Path,
    repo: &RepoName,
    includes_file: &Path,
    warnings: &mut Vec<String>,
) -> BTreeSet<PathBuf> {
    let mut entries = BTreeSet::new();
    let repo_include = repo_dir.join(".worktreeinclude");
    if let Ok(raw) = fs::read_to_string(&repo_include) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(rel) = safe_relative_include(trimmed) {
                entries.insert(rel);
            } else {
                warnings.push(format!(
                    "ignoring unsafe .worktreeinclude entry {trimmed:?} in {}",
                    repo_include.display()
                ));
            }
        }
    }
    match fs::read_to_string(includes_file) {
        Ok(raw) => match serde_json::from_str::<BTreeMap<String, Vec<String>>>(&raw) {
            Ok(map) => {
                if let Some(list) = map.get(repo.as_str()) {
                    for item in list {
                        if let Some(rel) = safe_relative_include(item) {
                            entries.insert(rel);
                        } else {
                            warnings.push(format!(
                                "ignoring unsafe include entry {item:?} for {repo} in {}",
                                includes_file.display()
                            ));
                        }
                    }
                }
            }
            Err(err) => warnings.push(format!(
                "ignoring unreadable includes file {}: {err}",
                includes_file.display()
            )),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => warnings.push(format!(
            "ignoring unreadable includes file {}: {err}",
            includes_file.display()
        )),
    }
    entries
}

fn sync_worktree_includes(
    repo_dir: &Path,
    slot_path: &Path,
    repo: &RepoName,
    includes_file: &Path,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for rel in collect_worktree_includes(repo_dir, repo, includes_file, &mut warnings) {
        let src = repo_dir.join(&rel);
        let dst = slot_path.join(&rel);
        if fs::symlink_metadata(&src).is_err() || fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            warnings.push(format!(
                "failed to create parent dir for {}: {err}",
                dst.display()
            ));
            continue;
        }
        if let Err(err) = symlink(&src, &dst) {
            warnings.push(format!(
                "failed to symlink {} -> {}: {err}",
                dst.display(),
                src.display()
            ));
        }
    }
    warnings
}

fn remove_result_symlinks(slot_path: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    for entry in dir_entries(slot_path) {
        let name = entry.file_name();
        let is_result_name = name
            .to_str()
            .is_some_and(|n| n == "result" || n.starts_with("result-"));
        if !is_result_name {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink())
            && let Err(err) = fs::remove_file(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warnings.push(format!(
                "failed to remove stale symlink {}: {err}",
                path.display()
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn normalize_path_resolves_symlinks_across_nonexistent_parent_dir() {
        let tmp = TempDir::new().expect("tempdir");
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        fs::create_dir_all(real.join("nix-config")).expect("mkdir");
        symlink(&real, &link).expect("symlink");

        let sneaky = link.join("nonexistent/../nix-config/file.txt");
        assert_eq!(
            normalize_path(&sneaky),
            fs::canonicalize(&real)
                .expect("canon")
                .join("nix-config/file.txt")
        );
        let relative = normalize_path(Path::new("foo/../bar"));
        assert!(relative.ends_with("bar") && relative.is_absolute());
    }

    #[test]
    fn expand_tilde_handles_home_prefixes() {
        let home = Path::new("/home/alice");
        assert_eq!(expand_tilde(Path::new("~"), home), home);
        assert_eq!(
            expand_tilde(Path::new("~/sub/dir"), home),
            Path::new("/home/alice/sub/dir")
        );
        assert_eq!(
            expand_tilde(Path::new("~other/sub"), home),
            Path::new("~other/sub")
        );
        assert_eq!(
            expand_tilde(Path::new("/abs/path"), home),
            Path::new("/abs/path")
        );
    }

    #[test]
    fn parse_slot_dir_name_rejects_leading_zeros_and_signs() {
        assert_eq!(parse_slot_dir_name("slot-1"), NonZeroU32::new(1));
        assert_eq!(parse_slot_dir_name("slot-42"), NonZeroU32::new(42));
        for bad in ["slot-0", "slot-01", "slot-+1", "slot--1", "slot-", "slot-x"] {
            assert_eq!(parse_slot_dir_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn deserialize_unix_secs_handles_ints_legacy_floats_and_rejects_overflow() {
        let make = |val: serde_json::Value| {
            serde_json::from_value::<Lease>(json!({
                "repo": "nix-config", "slot": 1, "workspace_name": "agy-nix-config-1",
                "path": "/tmp/slot-1", "conversation_id": "conv-1", "claimed_at": val,
            }))
        };
        assert_eq!(
            make(json!(1_700_000_000)).unwrap().claimed_at,
            1_700_000_000
        );
        assert_eq!(
            make(json!(1_700_000_000.75)).unwrap().claimed_at,
            1_700_000_000
        );
        for bad in [json!(-1), json!(-0.5), json!(1e30), json!("not-a-number")] {
            assert!(make(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn identifiers_reject_metachars_and_support_str_borrow() {
        for bad in [
            "", ".", "..", ".hidden", "a/b", "a b", "a;b", "$HOME", "a'b",
        ] {
            assert!(RepoName::try_new(bad).is_err(), "repo {bad:?}");
            assert!(ConversationId::try_new(bad).is_err(), "conv {bad:?}");
        }
        let repo_err = RepoName::try_new("../bad").unwrap_err().to_string();
        assert!(
            repo_err.contains("repository name") && repo_err.contains("../bad"),
            "{repo_err}"
        );
        let conv_err = ConversationId::try_new("a/b").unwrap_err().to_string();
        assert!(
            conv_err.contains("conversation id") && conv_err.contains("a/b"),
            "{conv_err}"
        );
        let map = BTreeMap::from([(RepoName::try_new("nix-config").unwrap(), 1)]);
        assert_eq!(map.get("nix-config"), Some(&1));
    }

    #[test]
    fn remove_result_symlinks_deletes_only_result_symlinks() {
        let tmp = TempDir::new().expect("tempdir");
        let target_dir = tmp.path().join("target-dir");
        let target_file = tmp.path().join("target-file");
        let regular_result_dir = tmp.path().join("result-cache");
        fs::create_dir_all(&target_dir).expect("mkdir target");
        fs::create_dir_all(&regular_result_dir).expect("mkdir result-cache");
        fs::write(&target_file, "keep").expect("write target");
        fs::write(tmp.path().join("result-notes"), "keep").expect("write result-notes");
        fs::write(regular_result_dir.join("keep.txt"), "keep").expect("write keep");

        symlink("/nix/store/nonexistent-result", tmp.path().join("result")).expect("symlink");
        symlink(&target_dir, tmp.path().join("result-1")).expect("symlink dir");
        symlink(&target_file, tmp.path().join("result-dev")).expect("symlink file");
        symlink(&target_file, tmp.path().join("other")).expect("symlink other");

        assert_eq!(remove_result_symlinks(tmp.path()), [] as [String; 0]);

        for removed in ["result", "result-1", "result-dev"] {
            assert!(
                fs::symlink_metadata(tmp.path().join(removed)).is_err(),
                "{removed} symlink should be removed"
            );
        }
        assert!(fs::symlink_metadata(tmp.path().join("other")).is_ok());
        assert!(tmp.path().join("result-notes").is_file());
        assert!(regular_result_dir.join("keep.txt").is_file());
        assert!(target_dir.is_dir());
        assert!(target_file.is_file());

        let tmp_regular = TempDir::new().expect("tempdir regular");
        fs::write(tmp_regular.path().join("result"), "not a symlink").expect("write result");
        assert_eq!(
            remove_result_symlinks(tmp_regular.path()),
            [] as [String; 0]
        );
        assert!(tmp_regular.path().join("result").is_file());
    }
}
