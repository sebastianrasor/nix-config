//! Pooled Jujutsu workspace leasing for concurrent Antigravity sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::num::NonZeroU32;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};

pub const DEFAULT_WORKSPACE_ROOT: &str = "/var/lib/antigravity/home/workspace";
/// Default idle timeout before a *clean* leased slot may be reclaimed by another session (30 min).
pub const DEFAULT_STALE_TIMEOUT: Duration = Duration::from_mins(30);

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Structured error returned by workspace pool operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PoolError {
    #[error("invalid repository name: {0:?}")]
    InvalidRepoName(String),

    #[error("invalid conversation id: {0:?}")]
    InvalidConversationId(String),

    #[error("not a canonical jj repository: {}", .0.display())]
    NotCanonicalRepo(PathBuf),

    #[error(
        "refusing to release dirty workspace {} (state={state}); park @ on main@origin (`jj --no-pager new main@origin`) first or pass --force",
        path.display()
    )]
    DirtyWorkspace {
        path: PathBuf,
        state: WorkspaceState,
    },

    #[error("jj command `{args}` failed: {detail}")]
    JjCommandFailed { args: String, detail: String },

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },

    #[error("{context}: {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },
}

/// Validated canonical repository directory name (single non-hidden path component).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoName(String);

impl RepoName {
    /// Validate and construct a `RepoName`.
    ///
    /// # Errors
    /// Returns [`PoolError::InvalidRepoName`] if the name is empty, starts with `.`,
    /// contains path separators or NUL/control characters, or is `.`/`..`.
    pub fn parse(raw: impl Into<String>) -> Result<Self, PoolError> {
        let s = raw.into();
        let valid = !s.is_empty()
            && s != "."
            && s != ".."
            && !s.starts_with('.')
            && !s.contains('/')
            && !s.contains('\\')
            && s.bytes().all(|b| !b.is_ascii_control());
        if !valid {
            return Err(PoolError::InvalidRepoName(s));
        }
        Ok(Self(s))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for RepoName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RepoName {
    type Err = PoolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for RepoName {
    type Error = PoolError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<RepoName> for String {
    fn from(value: RepoName) -> Self {
        value.0
    }
}

/// Validated Antigravity conversation identifier safe for use as a single filename segment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ConversationId(String);

impl ConversationId {
    /// Validate and construct a `ConversationId`.
    ///
    /// Only ASCII alphanumeric characters plus `-`, `_`, and `.` are permitted, and
    /// `.` / `..` / leading `.` are rejected to prevent path traversal.
    ///
    /// # Errors
    /// Returns [`PoolError::InvalidConversationId`] if validation fails.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, PoolError> {
        let trimmed = raw.as_ref().trim();
        let valid = !trimmed.is_empty()
            && trimmed != "."
            && trimmed != ".."
            && !trimmed.starts_with('.')
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !valid {
            return Err(PoolError::InvalidConversationId(raw.as_ref().to_owned()));
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Up to 8 leading characters for compact human-readable display.
    #[must_use]
    pub fn short(&self) -> &str {
        // Safe: `ConversationId` guarantees ASCII bytes only.
        &self.0[..self.0.len().min(8)]
    }
}

impl AsRef<str> for ConversationId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ConversationId {
    type Err = PoolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for ConversationId {
    type Error = PoolError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ConversationId> for String {
    fn from(value: ConversationId) -> Self {
        value.0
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

impl WorkspaceState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Broken => "broken",
        }
    }
}

impl fmt::Display for WorkspaceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Policy controlling when [`WorkspacePool::release`] permits freeing a leased slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseMode {
    /// Release only when `@` is empty and undescribed; error if dirty.
    IfClean,
    /// Release only when `@` is empty, undescribed, and all parents are immutable; silently keep otherwise.
    IfParked,
    /// Release unconditionally, even if `@` has uncommitted edits or a description.
    Force,
}

/// Deserialize a Unix timestamp accepting either integer or legacy floating-point seconds.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Legacy float Unix timestamps are clamped to non-negative finite seconds before truncating to u64."
)]
fn deserialize_unix_secs<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IntOrFloat {
        Int(u64),
        Float(f64),
    }

    match IntOrFloat::deserialize(deserializer)? {
        IntOrFloat::Int(v) => Ok(v),
        IntOrFloat::Float(v) if v.is_finite() && v >= 0.0 => Ok(v.trunc() as u64),
        IntOrFloat::Float(_) => Err(serde::de::Error::custom(
            "timestamp must be a non-negative finite number",
        )),
    }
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolConfig {
    root: PathBuf,
    state_dir: PathBuf,
    brain_dir: PathBuf,
    stale_timeout: Duration,
}

impl PoolConfig {
    #[must_use]
    pub fn new(
        root: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        brain_dir: impl Into<PathBuf>,
        stale_timeout: Duration,
    ) -> Self {
        Self {
            root: normalize_path(&root.into()),
            state_dir: normalize_path(&state_dir.into()),
            brain_dir: normalize_path(&brain_dir.into()),
            stale_timeout,
        }
    }

    #[must_use]
    pub fn from_env() -> Self {
        let home = home_dir();

        let root_raw = env::var_os("AGY_WS_ROOT")
            .map_or_else(|| PathBuf::from(DEFAULT_WORKSPACE_ROOT), PathBuf::from);
        let root = normalize_path(&expand_tilde(&root_raw, &home));

        let state_raw = env::var_os("AGY_WS_STATE_DIR")
            .map_or_else(|| home.join(".local/state/agy-ws"), PathBuf::from);
        let state_dir = normalize_path(&expand_tilde(&state_raw, &home));

        let brain_raw = env::var_os("AGY_WS_BRAIN_DIR")
            .map_or_else(|| home.join(".gemini/antigravity-cli/brain"), PathBuf::from);
        let brain_dir = normalize_path(&expand_tilde(&brain_raw, &home));

        let stale_timeout = env::var("AGY_WS_STALE_SECONDS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .map_or(DEFAULT_STALE_TIMEOUT, Duration::from_secs);

        Self {
            root,
            state_dir,
            brain_dir,
            stale_timeout,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    #[must_use]
    pub fn brain_dir(&self) -> &Path {
        &self.brain_dir
    }

    #[must_use]
    pub const fn stale_timeout(&self) -> Duration {
        self.stale_timeout
    }

    #[must_use]
    pub fn worktrees_dir(&self) -> PathBuf {
        self.root.join(".worktrees")
    }

    #[must_use]
    pub fn repo_dir(&self, repo: &RepoName) -> PathBuf {
        self.root.join(repo.as_str())
    }

    #[must_use]
    pub fn repo_worktrees_dir(&self, repo: &RepoName) -> PathBuf {
        self.worktrees_dir().join(repo.as_str())
    }

    #[must_use]
    pub fn lease_dir(&self, repo: &RepoName) -> PathBuf {
        self.state_dir.join("leases").join(repo.as_str())
    }

    #[must_use]
    pub fn lease_file(&self, repo: &RepoName, slot: NonZeroU32) -> PathBuf {
        self.lease_dir(repo).join(format!("slot-{slot}.json"))
    }

    #[must_use]
    pub fn lock_file(&self, repo: &RepoName) -> PathBuf {
        self.state_dir
            .join("locks")
            .join(format!("{}.flock", repo.as_str()))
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
        let Ok(entries) = fs::read_dir(self.config.root()) else {
            return Vec::new();
        };
        let mut repos = Vec::new();
        for entry in entries.flatten() {
            let Some(name_str) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            let Ok(repo) = RepoName::parse(name_str) else {
                continue;
            };
            if is_canonical_jj_repo(&entry.path()) {
                repos.push(repo);
            }
        }
        repos.sort();
        repos
    }

    /// List active lease files, optionally scoped to a single repository.
    #[must_use]
    pub fn leases(&self, repo: Option<&RepoName>) -> Vec<Lease> {
        let leases_root = self.config.state_dir().join("leases");
        if !leases_root.is_dir() {
            return Vec::new();
        }
        let repo_dirs: Vec<PathBuf> = repo.map_or_else(
            || {
                let mut dirs: Vec<PathBuf> = fs::read_dir(&leases_root)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                dirs.sort();
                dirs
            },
            |r| vec![leases_root.join(r.as_str())],
        );

        let mut result = Vec::new();
        for dir in repo_dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("slot-"))
                        && p.extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                })
                .collect();
            paths.sort();
            for p in paths {
                if let Some(lease) = read_lease(&p) {
                    result.push(lease);
                }
            }
        }
        result
    }

    /// List all leases currently owned by `conv_id`.
    #[must_use]
    pub fn leases_for(&self, conv_id: &ConversationId) -> Vec<Lease> {
        self.leases(None)
            .into_iter()
            .filter(|l| &l.conversation_id == conv_id)
            .collect()
    }

    /// Claim an isolated `jj` workspace for `(repo, conv_id)` using the current wall clock.
    ///
    /// # Errors
    /// Returns an error if `repo` is not a canonical `jj` repository, locking/I/O fails,
    /// or `jj workspace add` fails.
    pub fn claim(&self, repo: &RepoName, conv_id: &ConversationId) -> Result<Lease, PoolError> {
        self.claim_at(repo, conv_id, SystemTime::now())
    }

    /// Deterministic variant of [`Self::claim`] accepting an explicit timestamp for testing.
    ///
    /// # Errors
    /// Returns an error if `repo` is not a canonical `jj` repository, locking/I/O fails,
    /// or `jj workspace add` fails.
    pub fn claim_at(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        now: SystemTime,
    ) -> Result<Lease, PoolError> {
        let now_secs = system_time_to_unix_secs(now);
        let repo_dir = self.config.repo_dir(repo);
        if !is_canonical_jj_repo(&repo_dir) {
            return Err(PoolError::NotCanonicalRepo(repo_dir));
        }

        let _guard = acquire_repo_lock(&self.config, repo)?;
        let existing_slots = list_existing_slots(&self.config, repo);
        let mut leases_by_slot = self.load_and_gc_leases(repo);

        // 1. Idempotency: return existing valid lease for this conversation.
        let existing_owned = leases_by_slot
            .iter()
            .find(|(_, l)| &l.conversation_id == conv_id)
            .map(|(slot, _)| *slot);
        if let Some(slot_num) = existing_owned
            && let Some(mut lease) = leases_by_slot.remove(&slot_num)
        {
            lease.claimed_at = now_secs;
            atomic_write_json(&self.config.lease_file(repo, slot_num), &lease)?;
            return Ok(lease);
        }

        // 2. Reuse lowest-numbered clean slot that is unleased or has a stale lease.
        for (slot_num, slot_path) in &existing_slots {
            if let Some(lease) = leases_by_slot.get(slot_num)
                && !self.is_lease_stale(lease, now_secs)
            {
                continue;
            }
            if workspace_state(slot_path, true) != WorkspaceState::Clean {
                continue;
            }
            let new_lease = Lease {
                repo: repo.clone(),
                slot: *slot_num,
                workspace_name: format!("agy-{repo}-{slot_num}"),
                path: slot_path.clone(),
                conversation_id: conv_id.clone(),
                claimed_at: now_secs,
            };
            atomic_write_json(&self.config.lease_file(repo, *slot_num), &new_lease)?;
            return Ok(new_lease);
        }

        // 3. Auto-grow: create a new pooled workspace slot.
        let mut used_nums: BTreeSet<u32> = existing_slots.iter().map(|(n, _)| n.get()).collect();
        used_nums.extend(leases_by_slot.keys().map(|n| n.get()));
        self.create_new_slot(repo, conv_id, now_secs, &repo_dir, &used_nums)
    }

    /// Release the lease held by `(repo, conv_id)` according to `mode`.
    ///
    /// # Errors
    /// Returns [`PoolError::DirtyWorkspace`] when `mode == ReleaseMode::IfClean` and the
    /// workspace is not clean, or [`PoolError::Io`] on lock failure.
    pub fn release(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        mode: ReleaseMode,
    ) -> Result<bool, PoolError> {
        let _guard = acquire_repo_lock(&self.config, repo)?;
        let mut released = false;
        for lease in self.leases(Some(repo)) {
            if &lease.conversation_id != conv_id {
                continue;
            }
            if lease.path.is_dir() && lease.path.join(".jj").exists() {
                match mode {
                    ReleaseMode::IfParked => {
                        if !is_workspace_parked(&lease.path) {
                            continue;
                        }
                    }
                    ReleaseMode::IfClean => {
                        let state = workspace_state(&lease.path, false);
                        if state != WorkspaceState::Clean {
                            return Err(PoolError::DirtyWorkspace {
                                path: lease.path,
                                state,
                            });
                        }
                    }
                    ReleaseMode::Force => {}
                }
            }
            let _ = fs::remove_file(self.config.lease_file(repo, lease.slot));
            released = true;
        }
        Ok(released)
    }

    /// Auto-release every lease owned by `conv_id` whose `@` is cleanly parked on an immutable parent.
    #[must_use]
    pub fn release_parked_for(&self, conv_id: &ConversationId) -> Vec<Lease> {
        let mut released = Vec::new();
        for lease in self.leases_for(conv_id) {
            if self
                .release(&lease.repo, conv_id, ReleaseMode::IfParked)
                .unwrap_or(false)
            {
                released.push(lease);
            }
        }
        released
    }

    /// Snapshot current pool status using the current wall clock.
    #[must_use]
    pub fn status(&self) -> PoolStatusReport {
        self.status_at(SystemTime::now())
    }

    /// Deterministic variant of [`Self::status`] accepting an explicit timestamp for testing.
    #[must_use]
    pub fn status_at(&self, now: SystemTime) -> PoolStatusReport {
        let now_secs = system_time_to_unix_secs(now);
        let mut all_repos: BTreeSet<RepoName> = self.discover_repos().into_iter().collect();
        for lease in self.leases(None) {
            all_repos.insert(lease.repo);
        }

        let mut repos = BTreeMap::new();
        for repo in all_repos {
            let leases_by_slot: BTreeMap<NonZeroU32, Lease> = self
                .leases(Some(&repo))
                .into_iter()
                .map(|l| (l.slot, l))
                .collect();
            let slots = list_existing_slots(&self.config, &repo)
                .into_iter()
                .map(|(slot_num, slot_path)| {
                    let lease = leases_by_slot.get(&slot_num);
                    let state = workspace_state(&slot_path, false);
                    SlotStatus {
                        slot: slot_num,
                        workspace_name: format!("agy-{repo}-{slot_num}"),
                        path: slot_path,
                        state,
                        conversation_id: lease.map(|l| l.conversation_id.clone()),
                        claimed_at: lease.map(|l| l.claimed_at),
                        stale: lease.is_some_and(|l| self.is_lease_stale(l, now_secs)),
                    }
                })
                .collect();
            repos.insert(
                repo.clone(),
                RepoStatus {
                    canonical_path: self.config.repo_dir(&repo),
                    slots,
                },
            );
        }

        PoolStatusReport {
            root: self.config.root().to_path_buf(),
            repos,
        }
    }

    /// Forget and remove excess clean, unleased (or stale) slots beyond `keep` per repo.
    ///
    /// # Errors
    /// Returns [`PoolError::Io`] if locking fails.
    pub fn prune(&self, repo: Option<&RepoName>, keep: usize) -> Result<Vec<PathBuf>, PoolError> {
        self.prune_at(repo, keep, SystemTime::now())
    }

    /// Deterministic variant of [`Self::prune`] accepting an explicit timestamp for testing.
    ///
    /// # Errors
    /// Returns [`PoolError::Io`] if locking fails.
    pub fn prune_at(
        &self,
        repo: Option<&RepoName>,
        keep: usize,
        now: SystemTime,
    ) -> Result<Vec<PathBuf>, PoolError> {
        let now_secs = system_time_to_unix_secs(now);
        let repos: Vec<RepoName> = repo.map_or_else(|| self.discover_repos(), |r| vec![r.clone()]);
        let mut removed = Vec::new();

        for rname in repos {
            let repo_dir = self.config.repo_dir(&rname);
            if !is_canonical_jj_repo(&repo_dir) {
                continue;
            }
            let _guard = acquire_repo_lock(&self.config, &rname)?;
            let leases_by_slot = self.load_and_gc_leases(&rname);
            let mut reclaimable = Vec::new();
            for (slot_num, slot_path) in list_existing_slots(&self.config, &rname) {
                if let Some(lease) = leases_by_slot.get(&slot_num)
                    && !self.is_lease_stale(lease, now_secs)
                {
                    continue;
                }
                if workspace_state(&slot_path, false) != WorkspaceState::Clean {
                    continue;
                }
                reclaimable.push((slot_num, slot_path));
            }
            for (slot_num, slot_path) in reclaimable.into_iter().skip(keep) {
                let ws_name = format!("agy-{rname}-{slot_num}");
                let _ = run_jj(&["workspace", "forget", &ws_name], &repo_dir);
                let _ = fs::remove_file(self.config.lease_file(&rname, slot_num));
                let _ = fs::remove_dir_all(&slot_path);
                removed.push(slot_path);
            }
        }

        Ok(removed)
    }

    /// Load leases for `repo` (under repo lock) and delete orphan lease files whose
    /// backing slot directory no longer exists.
    fn load_and_gc_leases(&self, repo: &RepoName) -> BTreeMap<NonZeroU32, Lease> {
        let mut map = BTreeMap::new();
        for lease in self.leases(Some(repo)) {
            if lease.path.is_dir() && lease.path.join(".jj").exists() {
                map.insert(lease.slot, lease);
            } else {
                let _ = fs::remove_file(self.config.lease_file(repo, lease.slot));
            }
        }
        map
    }

    fn owner_last_activity(&self, lease: &Lease) -> u64 {
        let mut latest = lease.claimed_at;
        let mut candidates = vec![
            self.config
                .brain_dir()
                .join(lease.conversation_id.as_str())
                .join(".system_generated/logs/transcript.jsonl"),
        ];
        if let Some(gemini_dir) = self.config.brain_dir().parent().and_then(Path::parent) {
            candidates.push(
                gemini_dir
                    .join("antigravity/brain")
                    .join(lease.conversation_id.as_str())
                    .join(".system_generated/logs/transcript.jsonl"),
            );
        }
        for path in candidates {
            if let Ok(meta) = fs::metadata(&path)
                && let Ok(modified) = meta.modified()
            {
                latest = latest.max(system_time_to_unix_secs(modified));
            }
        }
        latest
    }

    fn is_lease_stale(&self, lease: &Lease, now_secs: u64) -> bool {
        now_secs.saturating_sub(self.owner_last_activity(lease))
            > self.config.stale_timeout().as_secs()
    }

    fn create_new_slot(
        &self,
        repo: &RepoName,
        conv_id: &ConversationId,
        now_secs: u64,
        repo_dir: &Path,
        used_nums: &BTreeSet<u32>,
    ) -> Result<Lease, PoolError> {
        let registered = registered_jj_workspaces(repo_dir);
        let mut next: u32 = 1;
        while used_nums.contains(&next) || registered.contains(&format!("agy-{repo}-{next}")) {
            next = next.checked_add(1).ok_or_else(|| PoolError::Io {
                context: format!("exhausted slot numbers for {repo}"),
                source: io::Error::other("slot counter overflow"),
            })?;
        }
        let slot_num = NonZeroU32::new(next).expect("next starts at 1 and increments");
        let ws_name = format!("agy-{repo}-{slot_num}");
        let slot_path = self
            .config
            .repo_worktrees_dir(repo)
            .join(format!("slot-{slot_num}"));
        if let Some(parent) = slot_path.parent() {
            fs::create_dir_all(parent).map_err(|source| PoolError::Io {
                context: format!("failed to create {}", parent.display()),
                source,
            })?;
        }

        let base_rev = resolve_base_revset(repo_dir);
        let slot_path_str = slot_path.to_string_lossy();
        let args = [
            "workspace",
            "add",
            slot_path_str.as_ref(),
            "--name",
            &ws_name,
            "-r",
            base_rev,
        ];
        let out = run_jj(&args, repo_dir)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim().to_owned()
            } else {
                stderr.trim().to_owned()
            };
            return Err(PoolError::JjCommandFailed {
                args: args.join(" "),
                detail,
            });
        }

        let new_lease = Lease {
            repo: repo.clone(),
            slot: slot_num,
            workspace_name: ws_name,
            path: slot_path,
            conversation_id: conv_id.clone(),
            claimed_at: now_secs,
        };
        atomic_write_json(&self.config.lease_file(repo, slot_num), &new_lease)?;
        Ok(new_lease)
    }
}

#[must_use]
pub fn home_dir() -> PathBuf {
    env::var_os("HOME").map_or_else(|| PathBuf::from("/var/lib/antigravity/home"), PathBuf::from)
}

#[must_use]
pub fn system_time_to_unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[must_use]
pub fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Resolve symlinks on existing ancestors while preserving non-existent suffixes.
#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut existing = path.to_path_buf();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        if !existing.pop() {
            break;
        }
    }
    let mut base = fs::canonicalize(&existing).unwrap_or(existing);
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    let mut out = PathBuf::new();
    for comp in base.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[must_use]
pub fn parse_slot_dir_name(name: &str) -> Option<NonZeroU32> {
    let rest = name.strip_prefix("slot-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok().and_then(NonZeroU32::new)
}

/// True when `path` is the primary (default) `jj` workspace of a repository.
///
/// In Jujutsu, the primary workspace stores repo data in `.jj/repo/` (a directory),
/// whereas secondary workspaces created by `jj workspace add` have `.jj/repo` as a file.
#[must_use]
pub fn is_canonical_jj_repo(path: &Path) -> bool {
    path.is_dir() && path.join(".jj").join("repo").is_dir()
}

/// True when `@` is empty, undescribed, and all its parents are immutable.
#[must_use]
pub fn is_workspace_parked(slot_path: &Path) -> bool {
    if !slot_path.join(".jj").exists() {
        return false;
    }
    let args = [
        "log",
        "-r",
        "@",
        "--no-graph",
        "-T",
        r#"if(empty && description == "" && parents.all(|p| p.immutable()), "parked", "active")"#,
    ];
    run_jj(&args, slot_path).is_ok_and(|out| {
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "parked"
    })
}

/// Return a concise one-line status summary for a `jj` workspace, or `None` on error.
#[must_use]
pub fn compact_workspace_status(slot_path: &Path) -> Option<String> {
    if !slot_path.join(".jj").exists() {
        return None;
    }
    let args = [
        "log",
        "-r",
        "@",
        "--no-graph",
        "-T",
        r#"change_id.short(8) ++ " " ++ if(empty, "(empty)", "(modified)") ++ " " ++ if(description == "", "(no description)", description.first_line())"#,
    ];
    let out = run_jj(&args, slot_path).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

struct RepoLockGuard {
    _file: File,
}

fn acquire_repo_lock(config: &PoolConfig, repo: &RepoName) -> Result<RepoLockGuard, PoolError> {
    let lock_path = config.lock_file(repo);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|source| PoolError::Io {
            context: format!("failed to create lock dir {}", parent.display()),
            source,
        })?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|source| PoolError::Io {
            context: format!("failed to open lock file {}", lock_path.display()),
            source,
        })?;
    file.lock().map_err(|source| PoolError::Io {
        context: format!("failed to lock {}", lock_path.display()),
        source,
    })?;
    Ok(RepoLockGuard { _file: file })
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), PoolError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| PoolError::Io {
            context: format!("failed to create {}", parent.display()),
            source,
        })?;
    }
    let mut data = serde_json::to_string_pretty(value).map_err(|source| PoolError::Json {
        context: format!("failed to serialize {}", path.display()),
        source,
    })?;
    data.push('\n');

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{seq}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("lease"),
        std::process::id()
    );
    let tmp = path.with_file_name(tmp_name);

    if let Err(source) = fs::write(&tmp, data) {
        let _ = fs::remove_file(&tmp);
        return Err(PoolError::Io {
            context: format!("failed to write {}", tmp.display()),
            source,
        });
    }
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(PoolError::Io {
            context: format!("failed to rename {} -> {}", tmp.display(), path.display()),
            source,
        });
    }
    Ok(())
}

fn read_lease(path: &Path) -> Option<Lease> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn run_jj(args: &[&str], cwd: &Path) -> Result<Output, PoolError> {
    Command::new("jj")
        .arg("--no-pager")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|source| PoolError::Io {
            context: "failed to execute jj".to_owned(),
            source,
        })
}

fn workspace_state(slot_path: &Path, allow_update_stale: bool) -> WorkspaceState {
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
    let Ok(mut out) = run_jj(&query, slot_path) else {
        return WorkspaceState::Broken;
    };
    if !out.status.success()
        && allow_update_stale
        && String::from_utf8_lossy(&out.stderr)
            .to_ascii_lowercase()
            .contains("stale")
        && let Ok(upd) = run_jj(&["workspace", "update-stale"], slot_path)
        && upd.status.success()
        && let Ok(retry) = run_jj(&query, slot_path)
    {
        out = retry;
    }
    if !out.status.success() {
        return WorkspaceState::Broken;
    }
    if String::from_utf8_lossy(&out.stdout).trim() == "clean" {
        WorkspaceState::Clean
    } else {
        WorkspaceState::Dirty
    }
}

fn list_existing_slots(config: &PoolConfig, repo: &RepoName) -> Vec<(NonZeroU32, PathBuf)> {
    let wt_dir = config.repo_worktrees_dir(repo);
    let Ok(entries) = fs::read_dir(&wt_dir) else {
        return Vec::new();
    };
    let mut slots: Vec<(NonZeroU32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let num = parse_slot_dir_name(e.file_name().to_str()?)?;
            Some((num, path))
        })
        .collect();
    slots.sort_by_key(|(num, _)| *num);
    slots
}

fn registered_jj_workspaces(repo_dir: &Path) -> BTreeSet<String> {
    let Ok(out) = run_jj(&["workspace", "list", "-T", r#"name ++ "\n""#], repo_dir) else {
        return BTreeSet::new();
    };
    if !out.status.success() {
        return BTreeSet::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn resolve_base_revset(repo_dir: &Path) -> &'static str {
    for rev in ["main@origin", "trunk()"] {
        if let Ok(out) = run_jj(
            &["log", "-r", rev, "--no-graph", "-T", "commit_id"],
            repo_dir,
        ) && out.status.success()
            && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
        {
            return rev;
        }
    }
    "@"
}
