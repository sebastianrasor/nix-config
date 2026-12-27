//! Pooled Jujutsu workspace leasing for concurrent Antigravity sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_WORKSPACE_ROOT: &str = "/var/lib/antigravity/home/workspace";
pub const DEFAULT_STALE_SECONDS: f64 = 1800.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub repo: String,
    pub slot: u32,
    pub workspace_name: String,
    pub path: String,
    pub conversation_id: String,
    pub claimed_at: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SlotStatus {
    pub slot: u32,
    pub workspace_name: String,
    pub path: String,
    pub state: String,
    pub conversation_id: Option<String>,
    pub claimed_at: Option<f64>,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepoStatus {
    pub canonical_path: String,
    pub slots: Vec<SlotStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PoolStatusReport {
    pub root: String,
    pub repos: BTreeMap<String, RepoStatus>,
}

#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub root: PathBuf,
    pub state_dir: PathBuf,
    pub brain_dir: PathBuf,
    pub stale_seconds: f64,
}

#[derive(Debug)]
pub struct PoolError(String);

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PoolError {}

impl PoolError {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl PoolConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let home = env::var_os("HOME")
            .map_or_else(|| PathBuf::from("/var/lib/antigravity/home"), PathBuf::from);

        let root_raw = env::var_os("AGY_WS_ROOT")
            .map_or_else(|| PathBuf::from(DEFAULT_WORKSPACE_ROOT), PathBuf::from);
        let root = normalize_path(&expand_tilde(&root_raw, &home));

        let state_raw = env::var_os("AGY_WS_STATE_DIR")
            .map_or_else(|| home.join(".local/state/agy-ws"), PathBuf::from);
        let state_dir = normalize_path(&expand_tilde(&state_raw, &home));

        let brain_raw = env::var_os("AGY_WS_BRAIN_DIR")
            .map_or_else(|| home.join(".gemini/antigravity-cli/brain"), PathBuf::from);
        let brain_dir = normalize_path(&expand_tilde(&brain_raw, &home));

        let stale_seconds = env::var("AGY_WS_STALE_SECONDS")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(DEFAULT_STALE_SECONDS);

        Self {
            root,
            state_dir,
            brain_dir,
            stale_seconds,
        }
    }

    #[must_use]
    pub fn worktrees_dir(&self) -> PathBuf {
        self.root.join(".worktrees")
    }

    #[must_use]
    pub fn repo_dir(&self, repo: &str) -> PathBuf {
        self.root.join(repo)
    }

    #[must_use]
    pub fn repo_worktrees_dir(&self, repo: &str) -> PathBuf {
        self.worktrees_dir().join(repo)
    }

    #[must_use]
    pub fn lease_dir(&self, repo: &str) -> PathBuf {
        self.state_dir.join("leases").join(repo)
    }

    #[must_use]
    pub fn lease_file(&self, repo: &str, slot: u32) -> PathBuf {
        self.lease_dir(repo).join(format!("slot-{slot}.json"))
    }

    #[must_use]
    pub fn lock_file(&self, repo: &str) -> PathBuf {
        self.state_dir.join("locks").join(format!("{repo}.flock"))
    }
}

#[must_use]
pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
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
    // Lexically collapse any remaining `.` / `..` components.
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
pub fn parse_slot_dir_name(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("slot-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok().filter(|n| *n > 0)
}

fn validate_repo_name(repo: &str) -> Result<&str, PoolError> {
    if repo.is_empty()
        || repo.contains('/')
        || repo.contains('\\')
        || repo == "."
        || repo == ".."
        || repo.starts_with('.')
    {
        return Err(PoolError::new(format!("invalid repository name: {repo:?}")));
    }
    Ok(repo)
}

fn validate_conv_id(conv_id: &str) -> Result<&str, PoolError> {
    let trimmed = conv_id.trim();
    if trimmed.is_empty() {
        return Err(PoolError::new("conversation_id must not be empty"));
    }
    Ok(trimmed)
}

/// True when `path` is the primary (default) jj workspace of a repository.
///
/// In Jujutsu, the primary workspace stores repo data in `.jj/repo/` (a directory),
/// whereas secondary workspaces created by `jj workspace add` have `.jj/repo` as a file.
#[must_use]
pub fn is_canonical_jj_repo(path: &Path) -> bool {
    path.is_dir() && path.join(".jj").join("repo").is_dir()
}

#[must_use]
pub fn discover_canonical_repos(config: &PoolConfig) -> Vec<String> {
    let Ok(entries) = fs::read_dir(&config.root) else {
        return Vec::new();
    };
    let mut repos = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if is_canonical_jj_repo(&entry.path()) {
            repos.push(name_str.to_owned());
        }
    }
    repos.sort();
    repos
}

struct RepoLockGuard {
    _file: File,
}

fn acquire_repo_lock(config: &PoolConfig, repo: &str) -> Result<RepoLockGuard, PoolError> {
    let lock_path = config.lock_file(repo);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PoolError::new(format!("failed to create lock dir: {e}")))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| PoolError::new(format!("failed to open lock file: {e}")))?;
    file.lock()
        .map_err(|e| PoolError::new(format!("failed to lock {}: {e}", lock_path.display())))?;
    Ok(RepoLockGuard { _file: file })
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), PoolError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PoolError::new(format!("failed to create {}: {e}", parent.display())))?;
    }
    let mut data = serde_json::to_string_pretty(value)
        .map_err(|e| PoolError::new(format!("failed to serialize json: {e}")))?;
    data.push('\n');
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, data)
        .map_err(|e| PoolError::new(format!("failed to write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, path)
        .map_err(|e| PoolError::new(format!("failed to rename {}: {e}", path.display())))?;
    Ok(())
}

fn read_lease(path: &Path) -> Option<Lease> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[must_use]
pub fn list_leases(config: &PoolConfig, repo: Option<&str>) -> Vec<Lease> {
    let leases_root = config.state_dir.join("leases");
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
        |r| vec![leases_root.join(r)],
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

#[must_use]
pub fn leases_for_conversation(config: &PoolConfig, conv_id: &str) -> Vec<Lease> {
    list_leases(config, None)
        .into_iter()
        .filter(|l| l.conversation_id == conv_id)
        .collect()
}

fn run_jj(args: &[&str], cwd: &Path) -> Result<Output, PoolError> {
    Command::new("jj")
        .arg("--no-pager")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| PoolError::new(format!("failed to execute jj: {e}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceState {
    Clean,
    Dirty,
    Broken,
}

impl WorkspaceState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Broken => "broken",
        }
    }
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

fn owner_last_activity(config: &PoolConfig, lease: &Lease) -> f64 {
    let mut latest = lease.claimed_at;
    let mut candidates = vec![
        config
            .brain_dir
            .join(&lease.conversation_id)
            .join(".system_generated/logs/transcript.jsonl"),
    ];
    if let Some(gemini_dir) = config.brain_dir.parent().and_then(Path::parent) {
        candidates.push(
            gemini_dir
                .join("antigravity/brain")
                .join(&lease.conversation_id)
                .join(".system_generated/logs/transcript.jsonl"),
        );
    }
    for path in candidates {
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(modified) = meta.modified()
            && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
        {
            latest = latest.max(dur.as_secs_f64());
        }
    }
    latest
}

fn is_lease_stale(config: &PoolConfig, lease: &Lease, now: f64) -> bool {
    (now - owner_last_activity(config, lease)) > config.stale_seconds
}

fn list_existing_slots(config: &PoolConfig, repo: &str) -> Vec<(u32, PathBuf)> {
    let wt_dir = config.repo_worktrees_dir(repo);
    let Ok(entries) = fs::read_dir(&wt_dir) else {
        return Vec::new();
    };
    let mut slots: Vec<(u32, PathBuf)> = entries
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

fn create_new_slot(
    config: &PoolConfig,
    repo: &str,
    conv_id: &str,
    now_ts: f64,
    repo_dir: &Path,
    used_nums: &BTreeSet<u32>,
) -> Result<Lease, PoolError> {
    let registered = registered_jj_workspaces(repo_dir);
    let mut next_num: u32 = 1;
    while used_nums.contains(&next_num) || registered.contains(&format!("agy-{repo}-{next_num}")) {
        next_num += 1;
    }

    let ws_name = format!("agy-{repo}-{next_num}");
    let slot_path = config
        .repo_worktrees_dir(repo)
        .join(format!("slot-{next_num}"));
    if let Some(parent) = slot_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PoolError::new(format!("failed to create {}: {e}", parent.display())))?;
    }
    let base_rev = resolve_base_revset(repo_dir);
    let slot_path_str = slot_path.to_string_lossy().into_owned();
    let out = run_jj(
        &[
            "workspace",
            "add",
            &slot_path_str,
            "--name",
            &ws_name,
            "-r",
            base_rev,
        ],
        repo_dir,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(PoolError::new(format!(
            "jj workspace add failed for {ws_name} ({slot_path_str}): {detail}"
        )));
    }

    let new_lease = Lease {
        repo: repo.to_owned(),
        slot: next_num,
        workspace_name: ws_name,
        path: slot_path_str,
        conversation_id: conv_id.to_owned(),
        claimed_at: now_ts,
    };
    atomic_write_json(&config.lease_file(repo, next_num), &new_lease)?;
    Ok(new_lease)
}

/// Claim an isolated jj workspace for `(repo, conv_id)`.
///
/// # Errors
/// Returns an error if the repo name or conversation ID is invalid, the repo is not a
/// canonical jj repository, locking/writing fails, or `jj workspace add` fails.
pub fn claim_workspace(
    config: &PoolConfig,
    repo: &str,
    conv_id: &str,
    now: Option<f64>,
) -> Result<Lease, PoolError> {
    let repo = validate_repo_name(repo)?;
    let conv_id = validate_conv_id(conv_id)?;
    let now_ts = now.unwrap_or_else(now_unix_secs);

    let repo_dir = config.repo_dir(repo);
    if !is_canonical_jj_repo(&repo_dir) {
        return Err(PoolError::new(format!(
            "{} is not a canonical jj repository",
            repo_dir.display()
        )));
    }

    let _guard = acquire_repo_lock(config, repo)?;
    let existing_slots = list_existing_slots(config, repo);
    let mut leases_by_slot: BTreeMap<u32, Lease> = list_leases(config, Some(repo))
        .into_iter()
        .map(|l| (l.slot, l))
        .collect();

    // 1. Idempotency: return existing valid lease for this conversation.
    let existing_owned: Option<u32> = leases_by_slot
        .iter()
        .find(|(_, l)| l.conversation_id == conv_id)
        .map(|(slot, _)| *slot);
    if let Some(slot_num) = existing_owned
        && let Some(mut lease) = leases_by_slot.remove(&slot_num)
    {
        let slot_path = PathBuf::from(&lease.path);
        if slot_path.is_dir() && slot_path.join(".jj").exists() {
            lease.claimed_at = now_ts;
            atomic_write_json(&config.lease_file(repo, slot_num), &lease)?;
            return Ok(lease);
        }
        let _ = fs::remove_file(config.lease_file(repo, slot_num));
    }

    // 2. Reuse lowest-numbered clean slot that is unleased or has a stale lease.
    for (slot_num, slot_path) in &existing_slots {
        if let Some(lease) = leases_by_slot.get(slot_num)
            && !is_lease_stale(config, lease, now_ts)
        {
            continue;
        }
        if workspace_state(slot_path, true) != WorkspaceState::Clean {
            continue;
        }
        let new_lease = Lease {
            repo: repo.to_owned(),
            slot: *slot_num,
            workspace_name: format!("agy-{repo}-{slot_num}"),
            path: slot_path.to_string_lossy().into_owned(),
            conversation_id: conv_id.to_owned(),
            claimed_at: now_ts,
        };
        atomic_write_json(&config.lease_file(repo, *slot_num), &new_lease)?;
        return Ok(new_lease);
    }

    // 3. Auto-grow: create a new pooled workspace slot.
    let mut used_nums: BTreeSet<u32> = existing_slots.iter().map(|(n, _)| *n).collect();
    used_nums.extend(leases_by_slot.keys().copied());
    create_new_slot(config, repo, conv_id, now_ts, &repo_dir, &used_nums)
}

/// Release the lease held by `(repo, conv_id)`.
///
/// # Errors
/// Returns an error if arguments are invalid, locking fails, or the workspace is dirty
/// and neither `force` nor `require_parked` is set.
pub fn release_workspace(
    config: &PoolConfig,
    repo: &str,
    conv_id: &str,
    force: bool,
    require_parked: bool,
) -> Result<bool, PoolError> {
    let repo = validate_repo_name(repo)?;
    let conv_id = validate_conv_id(conv_id)?;

    let _guard = acquire_repo_lock(config, repo)?;
    let mut released = false;
    for lease in list_leases(config, Some(repo)) {
        if lease.conversation_id != conv_id {
            continue;
        }
        let slot_path = PathBuf::from(&lease.path);
        if slot_path.is_dir() && slot_path.join(".jj").exists() {
            if require_parked {
                if !is_workspace_parked(&slot_path) {
                    continue;
                }
            } else if !force {
                let state = workspace_state(&slot_path, false);
                if state != WorkspaceState::Clean {
                    return Err(PoolError::new(format!(
                        "refusing to release dirty workspace {} (state={}). Park @ on main@origin (`jj --no-pager new main@origin`) first, or pass --force.",
                        slot_path.display(),
                        state.as_str()
                    )));
                }
            }
        }
        let _ = fs::remove_file(config.lease_file(repo, lease.slot));
        released = true;
    }
    Ok(released)
}

#[must_use]
pub fn release_parked_for_conversation(config: &PoolConfig, conv_id: &str) -> Vec<Lease> {
    let owned = leases_for_conversation(config, conv_id);
    let mut released = Vec::new();
    for lease in owned {
        if release_workspace(config, &lease.repo, conv_id, false, true).unwrap_or(false) {
            released.push(lease);
        }
    }
    released
}

#[must_use]
pub fn pool_status(config: &PoolConfig, now: Option<f64>) -> PoolStatusReport {
    let now_ts = now.unwrap_or_else(now_unix_secs);
    let mut all_repos: BTreeSet<String> = discover_canonical_repos(config).into_iter().collect();
    for lease in list_leases(config, None) {
        all_repos.insert(lease.repo);
    }

    let mut repos = BTreeMap::new();
    for repo in all_repos {
        let leases_by_slot: BTreeMap<u32, Lease> = list_leases(config, Some(&repo))
            .into_iter()
            .map(|l| (l.slot, l))
            .collect();
        let slots = list_existing_slots(config, &repo)
            .into_iter()
            .map(|(slot_num, slot_path)| {
                let lease = leases_by_slot.get(&slot_num);
                let state = workspace_state(&slot_path, false).as_str().to_owned();
                SlotStatus {
                    slot: slot_num,
                    workspace_name: format!("agy-{repo}-{slot_num}"),
                    path: slot_path.to_string_lossy().into_owned(),
                    state,
                    conversation_id: lease.map(|l| l.conversation_id.clone()),
                    claimed_at: lease.map(|l| l.claimed_at),
                    stale: lease.is_some_and(|l| is_lease_stale(config, l, now_ts)),
                }
            })
            .collect();
        repos.insert(
            repo.clone(),
            RepoStatus {
                canonical_path: config.repo_dir(&repo).to_string_lossy().into_owned(),
                slots,
            },
        );
    }

    PoolStatusReport {
        root: config.root.to_string_lossy().into_owned(),
        repos,
    }
}

/// Forget and remove excess clean, unleased slots beyond `keep` per repo.
///
/// # Errors
/// Returns an error if `repo` is invalid or locking fails.
pub fn prune_workspaces(
    config: &PoolConfig,
    repo: Option<&str>,
    keep: usize,
    now: Option<f64>,
) -> Result<Vec<String>, PoolError> {
    let now_ts = now.unwrap_or_else(now_unix_secs);
    let repos: Vec<String> = match repo {
        Some(r) => vec![validate_repo_name(r)?.to_owned()],
        None => discover_canonical_repos(config),
    };
    let mut removed = Vec::new();

    for rname in repos {
        let repo_dir = config.repo_dir(&rname);
        if !is_canonical_jj_repo(&repo_dir) {
            continue;
        }
        let _guard = acquire_repo_lock(config, &rname)?;
        let leases_by_slot: BTreeMap<u32, Lease> = list_leases(config, Some(&rname))
            .into_iter()
            .map(|l| (l.slot, l))
            .collect();
        let mut reclaimable = Vec::new();
        for (slot_num, slot_path) in list_existing_slots(config, &rname) {
            if let Some(lease) = leases_by_slot.get(&slot_num)
                && !is_lease_stale(config, lease, now_ts)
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
            let _ = fs::remove_file(config.lease_file(&rname, slot_num));
            let _ = fs::remove_dir_all(&slot_path);
            removed.push(slot_path.to_string_lossy().into_owned());
        }
    }

    Ok(removed)
}
