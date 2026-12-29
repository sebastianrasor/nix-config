//! SQLite state persistence for hosts, deployments, and streamed switch logs.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use deploy_protocol::{
    DeployPhase, MAX_RECOVERY_LOG_TAIL_BYTES, PathKind, RECOVERY_LOG_SEQ_BASE, RecoverySummary,
};
use rusqlite::{Connection, OptionalExtension, params};

const RETAIN_PER_HOST: i64 = 50;
pub const MAX_LOG_BYTES_PER_DEPLOYMENT: usize = 4 * 1024 * 1024;
pub const DEFAULT_RESTORING_STALE_TIMEOUT_SECONDS: u64 = 600;
const LOG_TRUNCATION_MARKER: &str = "\n... (log truncated at 4 MiB limit)\n";

const SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS hosts (
    host TEXT PRIMARY KEY,
    current_system TEXT,
    booted_system TEXT,
    desired_store_path TEXT,
    latest_deployment_id INTEGER,
    path_kind TEXT NOT NULL DEFAULT 'unknown',
    last_seen_at INTEGER,
    quarantined INTEGER NOT NULL DEFAULT 0,
    quarantine_reason TEXT
);

CREATE TABLE IF NOT EXISTS deployments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host TEXT NOT NULL,
    rev TEXT,
    store_path TEXT NOT NULL,
    previous_path TEXT,
    build_id INTEGER,
    req_build_id INTEGER,
    runlog_uuid TEXT,
    log_url TEXT,
    environment_url TEXT,
    gh_deployment_id INTEGER,
    gh_active_deployment_id INTEGER,
    check_run_id INTEGER,
    check_run_completed INTEGER NOT NULL DEFAULT 0,
    last_check_key TEXT,
    phase TEXT NOT NULL,
    queued_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER,
    updated_at INTEGER NOT NULL,
    timed_out INTEGER NOT NULL DEFAULT 0,
    diff TEXT,
    force INTEGER NOT NULL DEFAULT 0,
    is_rollback INTEGER NOT NULL DEFAULT 0,
    resumed_from_timeout INTEGER NOT NULL DEFAULT 0,
    superseded INTEGER NOT NULL DEFAULT 0,
    log_bytes INTEGER NOT NULL DEFAULT 0,
    recovery_summary TEXT,
    quarantined INTEGER NOT NULL DEFAULT 0,
    restoring_started_at INTEGER,
    stale_notified INTEGER NOT NULL DEFAULT 0,
    peer_hold_reason TEXT
);

CREATE INDEX IF NOT EXISTS idx_deployments_host_id ON deployments (host, id DESC);

CREATE TABLE IF NOT EXISTS deploy_log_chunks (
    deployment_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (deployment_id, seq),
    FOREIGN KEY (deployment_id) REFERENCES deployments(id) ON DELETE CASCADE
);
";

/// Stored host record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRecord {
    pub host: String,
    pub current_system: Option<String>,
    pub booted_system: Option<String>,
    pub desired_store_path: Option<String>,
    pub latest_deployment_id: Option<u64>,
    pub path_kind: PathKind,
    pub last_seen_at: Option<i64>,
    pub quarantined: bool,
    pub quarantine_reason: Option<String>,
}

/// Whether a deployment activates a NixOS store path or rolls back to the previous generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentKind {
    Deploy,
    Rollback,
}

/// Offline-timeout lifecycle state tracked for GitHub Deployment/Check Run banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutState {
    None,
    TimedOut,
    Resumed,
}

/// Stored deployment record.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent SQLite deployment columns"
)]
pub struct DeploymentRecord {
    pub id: u64,
    pub host: String,
    pub rev: Option<String>,
    pub store_path: String,
    pub previous_path: Option<String>,
    pub build_id: Option<u64>,
    pub req_build_id: Option<u64>,
    pub runlog_uuid: Option<String>,
    pub log_url: Option<String>,
    pub environment_url: Option<String>,
    pub gh_deployment_id: Option<u64>,
    pub gh_active_deployment_id: Option<u64>,
    pub check_run_id: Option<u64>,
    pub check_run_completed: bool,
    pub last_check_key: Option<String>,
    pub phase: DeployPhase,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub updated_at: i64,
    pub timeout: TimeoutState,
    pub diff: Option<String>,
    pub force: bool,
    pub kind: DeploymentKind,
    pub superseded: bool,
    pub recovery_summary: Option<String>,
    pub quarantined: bool,
    pub restoring_started_at: Option<i64>,
    pub stale_notified: bool,
    pub peer_hold_reason: Option<String>,
}

impl DeploymentRecord {
    /// Parse the stored JSON `recovery_summary` when present and valid.
    #[must_use]
    pub fn parsed_recovery_summary(&self) -> Option<RecoverySummary> {
        self.recovery_summary
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok())
    }
    #[must_use]
    pub const fn is_rollback(&self) -> bool {
        matches!(self.kind, DeploymentKind::Rollback)
    }

    #[must_use]
    pub const fn is_timed_out(&self) -> bool {
        matches!(self.timeout, TimeoutState::TimedOut)
    }

    #[must_use]
    pub const fn is_resumed_from_timeout(&self) -> bool {
        matches!(self.timeout, TimeoutState::Resumed)
    }

    #[must_use]
    pub fn effective_gh_deployment_id(&self) -> Option<u64> {
        self.gh_active_deployment_id
            .filter(|&id| id != 0)
            .or(self.gh_deployment_id)
    }

    #[must_use]
    pub fn non_empty_log_url(&self) -> Option<&str> {
        self.log_url.as_deref().filter(|s| !s.is_empty())
    }

    #[must_use]
    pub fn non_empty_environment_url(&self) -> Option<&str> {
        self.environment_url.as_deref().filter(|s| !s.is_empty())
    }

    #[must_use]
    pub fn duration_seconds(&self) -> Option<i64> {
        let (start, finish) = (self.started_at?, self.finished_at?);
        (finish >= start).then_some(finish - start)
    }
}

/// Parameters to insert a new deployment row.
#[derive(Debug, Clone)]
pub struct NewDeployment {
    pub host: String,
    pub rev: Option<String>,
    pub store_path: String,
    pub build_id: Option<u64>,
    pub req_build_id: Option<u64>,
    pub runlog_uuid: Option<String>,
    pub log_url: Option<String>,
    pub environment_url: Option<String>,
    pub now: i64,
    pub force: bool,
    pub initial_phase: DeployPhase,
    pub is_rollback: bool,
}

/// GitHub tracking metadata fields updated on an existing deployment row.
#[derive(Debug, Clone)]
pub struct GitHubMetaUpdate {
    pub gh_deployment_id: Option<u64>,
    pub gh_active_deployment_id: Option<u64>,
    pub check_run_id: Option<u64>,
    pub check_run_completed: bool,
    pub last_check_key: Option<String>,
}

/// Result of an ownership-checked phase update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseUpdateOutcome {
    Updated(Box<DeploymentRecord>),
    WrongHost,
    NotFound,
}

/// Result of an ownership-checked, byte-capped log chunk append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogAppendOutcome {
    Inserted { seq: u64, text: String },
    Ignored,
    WrongHost,
}

/// Parameters for updating a deployment's lifecycle phase and optional metadata.
#[derive(Debug, Clone)]
pub struct PhaseUpdate<'a> {
    pub phase: DeployPhase,
    pub previous_path: Option<&'a str>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub diff: Option<&'a str>,
    pub recovery_summary: Option<&'a str>,
    pub quarantined: bool,
    pub now: i64,
}

/// Thread-safe handle to the SQLite deployment state database.
#[derive(Debug, Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

fn i64_to_u64(col: usize, val: i64) -> rusqlite::Result<u64> {
    u64::try_from(val).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            col,
            rusqlite::types::Type::Integer,
            Box::new(err),
        )
    })
}

fn opt_i64_to_u64(col: usize, val: Option<i64>) -> rusqlite::Result<Option<u64>> {
    val.map(|v| i64_to_u64(col, v)).transpose()
}

fn row_to_deployment(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeploymentRecord> {
    let phase_raw: String = row.get(15)?;
    let phase = phase_raw.parse::<DeployPhase>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let timed_out = row.get::<_, i64>(20)? != 0;
    let is_rollback = row.get::<_, i64>(23)? != 0;
    let resumed_from_timeout = row.get::<_, i64>(24)? != 0;
    let timeout = if timed_out {
        TimeoutState::TimedOut
    } else if resumed_from_timeout {
        TimeoutState::Resumed
    } else {
        TimeoutState::None
    };
    Ok(DeploymentRecord {
        id: i64_to_u64(0, row.get(0)?)?,
        host: row.get(1)?,
        rev: row.get(2)?,
        store_path: row.get(3)?,
        previous_path: row.get(4)?,
        build_id: opt_i64_to_u64(5, row.get(5)?)?,
        req_build_id: opt_i64_to_u64(6, row.get(6)?)?,
        runlog_uuid: row.get(7)?,
        log_url: row.get(8)?,
        environment_url: row.get(9)?,
        gh_deployment_id: opt_i64_to_u64(10, row.get(10)?)?,
        gh_active_deployment_id: opt_i64_to_u64(11, row.get(11)?)?,
        check_run_id: opt_i64_to_u64(12, row.get(12)?)?,
        check_run_completed: row.get::<_, i64>(13)? != 0,
        last_check_key: row.get(14)?,
        phase,
        queued_at: row.get(16)?,
        started_at: row.get(17)?,
        finished_at: row.get(18)?,
        updated_at: row.get(19)?,
        timeout,
        diff: row.get(21)?,
        force: row.get::<_, i64>(22)? != 0,
        kind: if is_rollback {
            DeploymentKind::Rollback
        } else {
            DeploymentKind::Deploy
        },
        superseded: row.get::<_, i64>(25)? != 0,
        recovery_summary: row.get(26)?,
        quarantined: row.get::<_, i64>(27)? != 0,
        restoring_started_at: row.get(28)?,
        stale_notified: row.get::<_, i64>(29)? != 0,
        peer_hold_reason: row.get(30)?,
    })
}

const SELECT_DEPLOY_COLS: &str = "id, host, rev, store_path, previous_path, build_id, req_build_id, \
    runlog_uuid, log_url, environment_url, gh_deployment_id, gh_active_deployment_id, \
    check_run_id, check_run_completed, last_check_key, phase, queued_at, started_at, \
    finished_at, updated_at, timed_out, diff, force, is_rollback, resumed_from_timeout, \
    superseded, recovery_summary, quarantined, restoring_started_at, stale_notified, \
    peer_hold_reason";

const SELECT_HOST_COLS: &str = "host, current_system, booted_system, desired_store_path, \
    latest_deployment_id, path_kind, last_seen_at, quarantined, quarantine_reason";

fn row_to_host(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostRecord> {
    let path_raw: String = row.get(5)?;
    Ok(HostRecord {
        host: row.get(0)?,
        current_system: row.get(1)?,
        booted_system: row.get(2)?,
        desired_store_path: row.get(3)?,
        latest_deployment_id: opt_i64_to_u64(4, row.get(4)?)?,
        path_kind: path_raw.parse::<PathKind>().unwrap_or_else(|err| {
            tracing::warn!(raw = %path_raw, error = %err, "invalid path kind in SQLite; defaulting to unknown");
            PathKind::Unknown
        }),
        last_seen_at: row.get(6)?,
        quarantined: row.get::<_, i64>(7)? != 0,
        quarantine_reason: row.get(8)?,
    })
}

fn quarantine_reason_text(phase: DeployPhase, recovery_summary: Option<&str>) -> String {
    let parsed: Option<RecoverySummary> =
        recovery_summary.and_then(|raw| serde_json::from_str(raw).ok());
    if let Some(summary) = parsed {
        if let Some(stage) = summary.failed_stage {
            return stage.label().to_owned();
        }
        if let Some(detail) = summary.detail.filter(|s| !s.is_empty()) {
            return detail;
        }
    }
    phase.as_str().to_owned()
}

fn u64_to_i64(val: u64) -> anyhow::Result<i64> {
    i64::try_from(val).with_context(|| format!("integer {val} exceeds SQLite i64::MAX"))
}

fn opt_u64_to_i64(val: Option<u64>) -> anyhow::Result<Option<i64>> {
    val.map(u64_to_i64).transpose()
}

fn migrate_table_columns(
    conn: &Connection,
    table: &str,
    columns: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("inspect {table} columns"))?;
    let existing: std::collections::HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .with_context(|| format!("query {table} columns"))?
        .collect::<rusqlite::Result<_>>()
        .with_context(|| format!("collect {table} columns"))?;
    drop(stmt);

    for &(col, def) in columns {
        if !existing.contains(col) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])
                .with_context(|| format!("add {table}.{col} column"))?;
            if table == "deployments" && col == "log_bytes" {
                conn.execute(
                    "UPDATE deployments SET log_bytes = COALESCE(
                        (SELECT SUM(LENGTH(CAST(text AS BLOB)))
                         FROM deploy_log_chunks
                         WHERE deployment_id = deployments.id),
                        0
                    )",
                    [],
                )
                .context("backfill deployments.log_bytes")?;
            }
        }
    }
    Ok(())
}

fn migrate_deployments_columns(conn: &Connection) -> anyhow::Result<()> {
    migrate_table_columns(
        conn,
        "deployments",
        &[
            ("is_rollback", "INTEGER NOT NULL DEFAULT 0"),
            ("resumed_from_timeout", "INTEGER NOT NULL DEFAULT 0"),
            ("superseded", "INTEGER NOT NULL DEFAULT 0"),
            ("log_bytes", "INTEGER NOT NULL DEFAULT 0"),
            ("recovery_summary", "TEXT"),
            ("quarantined", "INTEGER NOT NULL DEFAULT 0"),
            ("restoring_started_at", "INTEGER"),
            ("stale_notified", "INTEGER NOT NULL DEFAULT 0"),
            ("peer_hold_reason", "TEXT"),
        ],
    )?;
    migrate_table_columns(
        conn,
        "hosts",
        &[
            ("quarantined", "INTEGER NOT NULL DEFAULT 0"),
            ("quarantine_reason", "TEXT"),
        ],
    )
}

fn apply_host_quarantine(
    tx: &Connection,
    host: &str,
    id: i64,
    phase: DeployPhase,
    recovery_summary: Option<&str>,
) -> anyhow::Result<()> {
    let reason = quarantine_reason_text(phase, recovery_summary);
    tx.execute(
        "UPDATE hosts SET quarantined = 1, quarantine_reason = ?2
         WHERE host = ?1
           AND (latest_deployment_id IS NULL OR latest_deployment_id <= ?3)",
        params![host, reason, id],
    )
    .context("set host quarantine")?;
    Ok(())
}

fn backfill_terminal_phase(
    tx: &Connection,
    existing: &DeploymentRecord,
    id: i64,
    host: &str,
    update: &PhaseUpdate<'_>,
) -> anyhow::Result<bool> {
    let can_fill = (existing.previous_path.is_none() && update.previous_path.is_some())
        || (existing.started_at.is_none() && update.started_at.is_some())
        || (existing.finished_at.is_none() && update.finished_at.is_some())
        || (existing.diff.is_none() && update.diff.is_some())
        || (existing.recovery_summary.is_none() && update.recovery_summary.is_some())
        || (!existing.quarantined && update.quarantined);
    if !can_fill {
        return Ok(false);
    }
    tx.execute(
        "UPDATE deployments SET
           previous_path = COALESCE(previous_path, ?2),
           started_at = COALESCE(started_at, ?3),
           finished_at = COALESCE(finished_at, ?4),
           diff = COALESCE(diff, ?5),
           recovery_summary = COALESCE(recovery_summary, ?6),
           quarantined = MAX(quarantined, ?7)
         WHERE id = ?1 AND host = ?8",
        params![
            id,
            update.previous_path,
            update.started_at,
            update.finished_at,
            update.diff,
            update.recovery_summary,
            i64::from(update.quarantined),
            host,
        ],
    )
    .context("backfill terminal deployment metadata")?;
    if update.quarantined {
        apply_host_quarantine(
            tx,
            &existing.host,
            id,
            update.phase,
            update.recovery_summary,
        )?;
    }
    Ok(true)
}

impl Store {
    fn init(conn: Connection) -> anyhow::Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )
        .context("configure SQLite pragmas")?;
        conn.execute_batch(SCHEMA_SQL)
            .context("initialize SQLite schema")?;
        migrate_deployments_columns(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Open (or create) the persistent SQLite database at `path`.
    ///
    /// # Errors
    /// Returns an error if creating parent directories or opening/migrating SQLite fails.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(parent)
                .with_context(|| format!("create database dir {}", parent.display()))?;
        }
        #[cfg(unix)]
        if !path.exists() {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path);
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open SQLite database {}", path.display()))?;
        Self::init(conn)
    }

    /// Open an isolated in-memory SQLite database (for tests).
    ///
    /// # Errors
    /// Returns an error if SQLite initialization fails.
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory SQLite")?;
        Self::init(conn)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("store mutex poisoned")
    }

    /// Execute a synchronous SQLite operation on Tokio's blocking thread pool.
    ///
    /// # Errors
    /// Returns an error if the blocking task panics or the closure returns an error.
    pub async fn run<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> anyhow::Result<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || f(&store))
            .await
            .context("SQLite blocking task failed")?
    }

    /// Update host state on agent `Hello`.
    ///
    /// # Errors
    /// Returns an error if the SQLite update fails.
    pub fn record_hello(
        &self,
        host: &str,
        current_system: Option<&str>,
        booted_system: Option<&str>,
        path_kind: PathKind,
        now: i64,
    ) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hosts (host, current_system, booted_system, path_kind, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(host) DO UPDATE SET
               current_system = COALESCE(?2, hosts.current_system),
               booted_system = COALESCE(?3, hosts.booted_system),
               path_kind = ?4,
               last_seen_at = ?5",
            params![host, current_system, booted_system, path_kind.as_str(), now],
        )
        .context("upsert host Hello")?;
        drop(conn);
        Ok(())
    }

    /// Update a host's observed path quality and heartbeat timestamp.
    ///
    /// # Errors
    /// Returns an error if the SQLite update fails.
    pub fn update_host_path(
        &self,
        host: &str,
        path_kind: PathKind,
        now: i64,
    ) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hosts (host, path_kind, last_seen_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(host) DO UPDATE SET path_kind = ?2, last_seen_at = ?3",
            params![host, path_kind.as_str(), now],
        )
        .context("update host path")?;
        drop(conn);
        Ok(())
    }

    /// Insert a new deployment row, update `hosts`, and prune old rows per host atomically.
    ///
    /// # Errors
    /// Returns an error if integer bounds fail or inserting/querying fails.
    pub fn create_deployment(&self, req: &NewDeployment) -> anyhow::Result<DeploymentRecord> {
        let build_id = opt_u64_to_i64(req.build_id)?;
        let req_build_id = opt_u64_to_i64(req.req_build_id)?;
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .context("begin create_deployment transaction")?;
        tx.execute(
            "INSERT INTO deployments (
                host, rev, store_path, build_id, req_build_id, runlog_uuid,
                log_url, environment_url, phase, queued_at, updated_at, force, is_rollback
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12)",
            params![
                req.host,
                req.rev,
                req.store_path,
                build_id,
                req_build_id,
                req.runlog_uuid,
                req.log_url,
                req.environment_url,
                req.initial_phase.as_str(),
                req.now,
                i64::from(req.force),
                i64::from(req.is_rollback),
            ],
        )
        .context("insert deployment")?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO hosts (host, desired_store_path, latest_deployment_id)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(host) DO UPDATE SET
               desired_store_path = ?2,
               latest_deployment_id = ?3",
            params![req.host, req.store_path, id],
        )
        .context("update host desired deployment")?;
        tx.execute(
            "DELETE FROM deployments
             WHERE host = ?1 AND id NOT IN (
                 SELECT id FROM deployments WHERE host = ?1 ORDER BY id DESC LIMIT ?2
             )",
            params![req.host, RETAIN_PER_HOST],
        )
        .context("prune old deployments")?;
        let sql = format!("SELECT {SELECT_DEPLOY_COLS} FROM deployments WHERE id = ?1");
        let rec = tx
            .query_row(&sql, params![id], row_to_deployment)
            .context("reload inserted deployment")?;
        tx.commit().context("commit create_deployment")?;
        drop(conn);
        Ok(rec)
    }

    /// Fetch a deployment by ID.
    ///
    /// # Errors
    /// Returns an error if the ID overflows `i64` or the query fails.
    pub fn get_deployment(&self, id: u64) -> anyhow::Result<Option<DeploymentRecord>> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let sql = format!("SELECT {SELECT_DEPLOY_COLS} FROM deployments WHERE id = ?1");
        let rec = conn
            .query_row(&sql, params![id], row_to_deployment)
            .optional()
            .context("query deployment by id")?;
        drop(conn);
        Ok(rec)
    }

    /// Fetch the most recent deployment for `host`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn latest_deployment_for_host(
        &self,
        host: &str,
    ) -> anyhow::Result<Option<DeploymentRecord>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SELECT_DEPLOY_COLS} FROM deployments WHERE host = ?1 ORDER BY id DESC LIMIT 1"
        );
        let rec = conn
            .query_row(&sql, params![host], row_to_deployment)
            .optional()
            .context("query latest deployment")?;
        drop(conn);
        Ok(rec)
    }

    /// Fetch the most recent non-rollback deployment for `host`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn latest_non_rollback_deployment_for_host(
        &self,
        host: &str,
    ) -> anyhow::Result<Option<DeploymentRecord>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SELECT_DEPLOY_COLS} FROM deployments
             WHERE host = ?1 AND is_rollback = 0 ORDER BY id DESC LIMIT 1"
        );
        let rec = conn
            .query_row(&sql, params![host], row_to_deployment)
            .optional()
            .context("query latest non-rollback deployment")?;
        drop(conn);
        Ok(rec)
    }

    /// Fetch recent deployments across the fleet (most recent first).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn recent_deployments(&self, limit: i64) -> anyhow::Result<Vec<DeploymentRecord>> {
        let conn = self.lock();
        let sql = format!("SELECT {SELECT_DEPLOY_COLS} FROM deployments ORDER BY id DESC LIMIT ?1");
        let mut stmt = conn.prepare(&sql).context("prepare recent deployments")?;
        let rows = stmt
            .query_map(params![limit], row_to_deployment)
            .context("query recent deployments")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect recent deployments")?;
        drop(stmt);
        drop(conn);
        Ok(rows)
    }

    /// Fetch a single host record by name.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn get_host(&self, host: &str) -> anyhow::Result<Option<HostRecord>> {
        let conn = self.lock();
        let sql = format!("SELECT {SELECT_HOST_COLS} FROM hosts WHERE host = ?1");
        let rec = conn
            .query_row(&sql, params![host], row_to_host)
            .optional()
            .context("query host by name")?;
        drop(conn);
        Ok(rec)
    }

    /// Return the most recent non-empty forensic snapshot recorded for `host`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn latest_forensic_snapshot_for_host(&self, host: &str) -> anyhow::Result<Option<String>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT recovery_summary FROM deployments
                 WHERE host = ?1 AND recovery_summary IS NOT NULL
                 ORDER BY id DESC LIMIT 20",
            )
            .context("prepare latest forensic snapshot query")?;
        let summaries = stmt
            .query_map(params![host], |row| row.get::<_, String>(0))
            .context("query forensic snapshots")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect forensic snapshots")?;
        drop(stmt);
        drop(conn);
        Ok(summaries.into_iter().find_map(|raw| {
            serde_json::from_str::<RecoverySummary>(&raw)
                .ok()
                .and_then(|s| s.forensic_snapshot)
                .filter(|s| !s.is_empty())
        }))
    }

    /// Fetch all known hosts (merged with `allowlisted_hosts`).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_hosts(&self, allowlisted_hosts: &[String]) -> anyhow::Result<Vec<HostRecord>> {
        let conn = self.lock();
        let sql = format!("SELECT {SELECT_HOST_COLS} FROM hosts ORDER BY host ASC");
        let mut stmt = conn.prepare(&sql).context("prepare list_hosts")?;
        let mut rows = stmt
            .query_map([], row_to_host)
            .context("query list_hosts")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect list_hosts")?;
        drop(stmt);
        drop(conn);
        for host in allowlisted_hosts {
            if !rows.iter().any(|r| &r.host == host) {
                rows.push(HostRecord {
                    host: host.clone(),
                    current_system: None,
                    booted_system: None,
                    desired_store_path: None,
                    latest_deployment_id: None,
                    path_kind: PathKind::Unknown,
                    last_seen_at: None,
                    quarantined: false,
                    quarantine_reason: None,
                });
            }
        }
        rows.sort_by(|a, b| a.host.cmp(&b.host));
        Ok(rows)
    }

    /// List latest queued non-timed-out, non-superseded deployments older than `queued_timeout_secs`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_timeout_candidates(
        &self,
        now: i64,
        queued_timeout_secs: u64,
    ) -> anyhow::Result<Vec<DeploymentRecord>> {
        let cutoff = now.saturating_sub(i64::try_from(queued_timeout_secs).unwrap_or(i64::MAX));
        let conn = self.lock();
        let sql = format!(
            "SELECT {SELECT_DEPLOY_COLS} FROM deployments
             WHERE id IN (SELECT latest_deployment_id FROM hosts WHERE latest_deployment_id IS NOT NULL)
               AND phase IN ('queued', 'waiting_for_peers')
               AND timed_out = 0
               AND superseded = 0
               AND peer_hold_reason IS NULL
               AND queued_at <= ?1"
        );
        let mut stmt = conn.prepare(&sql).context("prepare timeout candidates")?;
        let rows = stmt
            .query_map(params![cutoff], row_to_deployment)
            .context("query timeout candidates")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect timeout candidates")?;
        drop(stmt);
        drop(conn);
        Ok(rows)
    }

    /// List latest deployments stuck in `restoring_state` beyond `restoring_timeout_secs`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_stale_restoring_candidates(
        &self,
        now: i64,
        restoring_timeout_secs: u64,
    ) -> anyhow::Result<Vec<DeploymentRecord>> {
        let cutoff = now.saturating_sub(i64::try_from(restoring_timeout_secs).unwrap_or(i64::MAX));
        let conn = self.lock();
        let sql = format!(
            "SELECT {SELECT_DEPLOY_COLS} FROM deployments
             WHERE id IN (SELECT latest_deployment_id FROM hosts WHERE latest_deployment_id IS NOT NULL)
               AND phase = 'restoring_state'
               AND stale_notified = 0
               AND superseded = 0
               AND COALESCE(restoring_started_at, updated_at) <= ?1"
        );
        let mut stmt = conn
            .prepare(&sql)
            .context("prepare stale restoring candidates")?;
        let rows = stmt
            .query_map(params![cutoff], row_to_deployment)
            .context("query stale restoring candidates")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect stale restoring candidates")?;
        drop(stmt);
        drop(conn);
        Ok(rows)
    }

    /// List the latest `waiting_for_peers` deployment for `host` when non-superseded.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_waiting_self_host_deployments(
        &self,
        host: &str,
    ) -> anyhow::Result<Vec<DeploymentRecord>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SELECT_DEPLOY_COLS} FROM deployments
             WHERE id IN (SELECT latest_deployment_id FROM hosts WHERE host = ?1)
               AND phase = 'waiting_for_peers'
               AND superseded = 0"
        );
        let mut stmt = conn
            .prepare(&sql)
            .context("prepare waiting self-host query")?;
        let rows = stmt
            .query_map(params![host], row_to_deployment)
            .context("query waiting self-host deployments")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect waiting self-host deployments")?;
        drop(stmt);
        drop(conn);
        Ok(rows)
    }

    /// Update GitHub tracking metadata on a deployment row without overwriting timeout/superseded flags.
    ///
    /// # Errors
    /// Returns an error if integer bounds fail or the update fails.
    pub fn update_github_meta(&self, id: u64, meta: &GitHubMetaUpdate) -> anyhow::Result<()> {
        let id = u64_to_i64(id)?;
        let gh_deployment_id = opt_u64_to_i64(meta.gh_deployment_id)?;
        let gh_active_deployment_id = opt_u64_to_i64(meta.gh_active_deployment_id)?;
        let check_run_id = opt_u64_to_i64(meta.check_run_id)?;
        let conn = self.lock();
        conn.execute(
            "UPDATE deployments SET
               gh_deployment_id = ?2,
               gh_active_deployment_id = ?3,
               check_run_id = ?4,
               check_run_completed = ?5,
               last_check_key = ?6
             WHERE id = ?1",
            params![
                id,
                gh_deployment_id,
                gh_active_deployment_id,
                check_run_id,
                i64::from(meta.check_run_completed),
                meta.last_check_key,
            ],
        )
        .context("update deployment GitHub metadata")?;
        drop(conn);
        Ok(())
    }

    /// Update a deployment's phase atomically after verifying host ownership inside SQLite.
    ///
    /// Preserves terminal phases once reached, while permitting missing metadata
    /// (`previous_path`, `started_at`, `finished_at`, `diff`) to be backfilled for
    /// the same terminal phase.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or reading/updating the row fails.
    pub fn update_phase(
        &self,
        id: u64,
        host: &str,
        update: &PhaseUpdate<'_>,
    ) -> anyhow::Result<PhaseUpdateOutcome> {
        let id = u64_to_i64(id)?;
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .context("begin update_phase transaction")?;
        let sql = format!("SELECT {SELECT_DEPLOY_COLS} FROM deployments WHERE id = ?1");
        let Some(existing) = tx
            .query_row(&sql, params![id], row_to_deployment)
            .optional()
            .context("load deployment for phase update")?
        else {
            return Ok(PhaseUpdateOutcome::NotFound);
        };
        if existing.host != host {
            return Ok(PhaseUpdateOutcome::WrongHost);
        }
        if existing.phase.is_terminal() {
            if update.phase != existing.phase
                || !backfill_terminal_phase(&tx, &existing, id, host, update)?
            {
                return Ok(PhaseUpdateOutcome::Updated(Box::new(existing)));
            }
        } else {
            // Reject non-terminal phase regressions (e.g. delayed `Realising` after `Committing`).
            if let (Some(cur_rank), Some(new_rank)) = (
                existing.phase.non_terminal_rank(),
                update.phase.non_terminal_rank(),
            ) && new_rank < cur_rank
            {
                return Ok(PhaseUpdateOutcome::Updated(Box::new(existing)));
            }
            tx.execute(
                "UPDATE deployments SET
                   phase = ?2,
                   previous_path = COALESCE(?3, previous_path),
                   started_at = COALESCE(?4, started_at),
                   finished_at = COALESCE(?5, finished_at),
                   diff = COALESCE(?6, diff),
                   updated_at = ?7,
                   recovery_summary = COALESCE(?8, recovery_summary),
                   quarantined = MAX(quarantined, ?9),
                   restoring_started_at = CASE
                       WHEN ?2 = 'restoring_state' THEN COALESCE(restoring_started_at, ?7)
                       ELSE restoring_started_at
                   END,
                   stale_notified = CASE WHEN ?2 != 'restoring_state' THEN 0 ELSE stale_notified END,
                   peer_hold_reason = CASE WHEN ?2 != 'waiting_for_peers' THEN NULL ELSE peer_hold_reason END,
                   resumed_from_timeout = CASE
                       WHEN ?2 != 'queued' AND timed_out = 1 THEN 1
                       ELSE resumed_from_timeout
                   END,
                   timed_out = CASE WHEN ?2 != 'queued' THEN 0 ELSE timed_out END
                 WHERE id = ?1 AND host = ?10",
                params![
                    id,
                    update.phase.as_str(),
                    update.previous_path,
                    update.started_at,
                    update.finished_at,
                    update.diff,
                    update.now,
                    update.recovery_summary,
                    i64::from(update.quarantined),
                    host,
                ],
            )
            .context("update deployment phase")?;
            if update.phase == DeployPhase::Succeeded {
                tx.execute(
                    "UPDATE hosts SET current_system = ?2, quarantined = 0, quarantine_reason = NULL
                     WHERE host = ?1
                       AND (latest_deployment_id IS NULL OR latest_deployment_id <= ?3)",
                    params![existing.host, existing.store_path, id],
                )
                .context("update host current_system and clear quarantine on success")?;
            } else if update.quarantined {
                apply_host_quarantine(
                    &tx,
                    &existing.host,
                    id,
                    update.phase,
                    update.recovery_summary,
                )?;
            }
        }
        let updated = tx
            .query_row(&sql, params![id], row_to_deployment)
            .optional()
            .context("reload updated deployment")?;
        tx.commit().context("commit update_phase")?;
        drop(conn);
        Ok(updated.map_or(PhaseUpdateOutcome::NotFound, |rec| {
            PhaseUpdateOutcome::Updated(Box::new(rec))
        }))
    }

    /// Atomically record timeout completion only if the deployment is still `queued`.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn record_timeout_result(
        &self,
        id: u64,
        check_run_completed: bool,
        last_check_key: Option<&str>,
        mark_timed_out: bool,
        now: i64,
    ) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET
                   check_run_completed = ?2,
                   last_check_key = ?3,
                   timed_out = ?4,
                   updated_at = ?5
                 WHERE id = ?1 AND phase IN ('queued', 'waiting_for_peers')",
                params![
                    id,
                    i64::from(check_run_completed),
                    last_check_key,
                    i64::from(mark_timed_out),
                    now,
                ],
            )
            .context("record queued deployment timeout result")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Mark a still-queued (or waiting-for-peers) deployment as timed out (offline/asleep).
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn mark_timed_out(&self, id: u64, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET timed_out = 1, updated_at = ?2
                 WHERE id = ?1 AND phase IN ('queued', 'waiting_for_peers')",
                params![id, now],
            )
            .context("mark deployment timed out")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Clear `resumed_from_timeout` after GitHub sync has displayed the resume banner.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn clear_resumed_from_timeout(&self, id: u64) -> anyhow::Result<()> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        conn.execute(
            "UPDATE deployments SET resumed_from_timeout = 0 WHERE id = ?1",
            params![id],
        )
        .context("clear resumed_from_timeout")?;
        drop(conn);
        Ok(())
    }

    /// Mark a still-queued (or waiting-for-peers) deployment as superseded so orphan GitHub objects are not created.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn mark_superseded(&self, id: u64, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET superseded = 1, updated_at = ?2
                 WHERE id = ?1 AND phase IN ('queued', 'waiting_for_peers')",
                params![id, now],
            )
            .context("mark deployment superseded")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Transition a single `waiting_for_peers` deployment back to `queued`.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn reset_waiting_to_queued(&self, id: u64, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET phase = 'queued', updated_at = ?2
                 WHERE id = ?1 AND phase = 'waiting_for_peers'",
                params![id, now],
            )
            .context("reset waiting_for_peers deployment to queued")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Atomically claim a non-superseded `waiting_for_peers` deployment for dispatch
    /// by transitioning it to `queued` and clearing any `peer_hold_reason`.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn claim_waiting_for_dispatch(&self, id: u64, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments
                 SET phase = 'queued', peer_hold_reason = NULL, updated_at = ?2
                 WHERE id = ?1 AND phase = 'waiting_for_peers' AND superseded = 0",
                params![id, now],
            )
            .context("claim waiting_for_peers deployment for dispatch")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Mark a stale `restoring_state` deployment as having notified GitHub.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn mark_stale_notified(&self, id: u64, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET stale_notified = 1, updated_at = ?2
                 WHERE id = ?1 AND phase = 'restoring_state'",
                params![id, now],
            )
            .context("mark deployment stale_notified")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Record a persistent peer hold reason on a `waiting_for_peers` deployment.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn set_peer_hold_reason(&self, id: u64, reason: &str, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET peer_hold_reason = ?2, updated_at = ?3
                 WHERE id = ?1 AND phase = 'waiting_for_peers'",
                params![id, reason, now],
            )
            .context("set peer_hold_reason")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Clear any persistent peer hold reason on a deployment.
    ///
    /// # Errors
    /// Returns an error if `id` overflows `i64` or the update fails.
    pub fn clear_peer_hold_reason(&self, id: u64, now: i64) -> anyhow::Result<bool> {
        let id = u64_to_i64(id)?;
        let conn = self.lock();
        let rows = conn
            .execute(
                "UPDATE deployments SET peer_hold_reason = NULL, updated_at = ?2
                 WHERE id = ?1 AND peer_hold_reason IS NOT NULL",
                params![id, now],
            )
            .context("clear peer_hold_reason")?;
        drop(conn);
        Ok(rows > 0)
    }

    /// Persist a streamed switch log chunk idempotently with separate caps for regular logs
    /// (`4 MiB`) and recovery log replay chunks (`seq >= RECOVERY_LOG_SEQ_BASE`, `128 KiB`).
    ///
    /// # Errors
    /// Returns an error if integers overflow `i64` or SQLite operations fail.
    pub fn append_log_chunk(
        &self,
        deployment_id: u64,
        host: &str,
        seq: u64,
        text: &str,
    ) -> anyhow::Result<LogAppendOutcome> {
        let dep_id_i64 = u64_to_i64(deployment_id)?;
        let seq_i64 = u64_to_i64(seq)?;
        let is_recovery_chunk = seq >= RECOVERY_LOG_SEQ_BASE;
        let mut conn = self.lock();
        let tx = conn
            .transaction()
            .context("begin append_log_chunk transaction")?;
        let Some((owner, existing_bytes_i64)): Option<(String, i64)> = tx
            .query_row(
                "SELECT host, log_bytes FROM deployments WHERE id = ?1",
                params![dep_id_i64],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .context("verify deployment ownership for log chunk")?
        else {
            return Ok(LogAppendOutcome::Ignored);
        };
        if owner != host {
            return Ok(LogAppendOutcome::WrongHost);
        }
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM deploy_log_chunks WHERE deployment_id = ?1 AND seq = ?2",
                params![dep_id_i64, seq_i64],
                |row| row.get(0),
            )
            .optional()
            .context("check existing log chunk")?;
        if exists.is_some() {
            return Ok(LogAppendOutcome::Ignored);
        }
        let stored_text = if is_recovery_chunk {
            let base_i64 = u64_to_i64(RECOVERY_LOG_SEQ_BASE)?;
            let existing_recovery_i64: i64 = tx
                .query_row(
                    "SELECT COALESCE(SUM(LENGTH(CAST(text AS BLOB))), 0)
                     FROM deploy_log_chunks
                     WHERE deployment_id = ?1 AND seq >= ?2",
                    params![dep_id_i64, base_i64],
                    |row| row.get(0),
                )
                .context("measure existing recovery log bytes")?;
            let existing_recovery = usize::try_from(existing_recovery_i64).unwrap_or(usize::MAX);
            if existing_recovery >= MAX_RECOVERY_LOG_TAIL_BYTES {
                return Ok(LogAppendOutcome::Ignored);
            }
            let keep = MAX_RECOVERY_LOG_TAIL_BYTES.saturating_sub(existing_recovery);
            let end = text.floor_char_boundary(keep.min(text.len()));
            text[..end].to_owned()
        } else {
            let existing_bytes = usize::try_from(existing_bytes_i64).unwrap_or(usize::MAX);
            if existing_bytes > MAX_LOG_BYTES_PER_DEPLOYMENT {
                return Ok(LogAppendOutcome::Ignored);
            }
            if existing_bytes.saturating_add(text.len()) > MAX_LOG_BYTES_PER_DEPLOYMENT {
                let keep = MAX_LOG_BYTES_PER_DEPLOYMENT.saturating_sub(existing_bytes);
                let end = text.floor_char_boundary(keep.min(text.len()));
                let mut truncated = text[..end].to_owned();
                truncated.push_str(LOG_TRUNCATION_MARKER);
                truncated
            } else {
                text.to_owned()
            }
        };
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO deploy_log_chunks (deployment_id, seq, text)
                 SELECT ?1, ?2, ?3 FROM deployments WHERE id = ?1 AND host = ?4",
                params![dep_id_i64, seq_i64, stored_text, host],
            )
            .context("insert deploy log chunk")?;
        if inserted > 0 && !is_recovery_chunk {
            let added_bytes = i64::try_from(stored_text.len()).unwrap_or(i64::MAX);
            tx.execute(
                "UPDATE deployments SET log_bytes = log_bytes + ?2 WHERE id = ?1",
                params![dep_id_i64, added_bytes],
            )
            .context("increment deployment log_bytes")?;
        }
        tx.commit().context("commit append_log_chunk")?;
        drop(conn);
        if inserted > 0 {
            Ok(LogAppendOutcome::Inserted {
                seq,
                text: stored_text,
            })
        } else {
            Ok(LogAppendOutcome::Ignored)
        }
    }

    /// Read switch log chunks strictly after `after_seq` (or all chunks when `None`).
    ///
    /// # Errors
    /// Returns an error if integers overflow `i64` or the query fails.
    pub fn get_log_chunks_after(
        &self,
        deployment_id: u64,
        after_seq: Option<u64>,
    ) -> anyhow::Result<Vec<(u64, String)>> {
        let dep_id = u64_to_i64(deployment_id)?;
        let after = opt_u64_to_i64(after_seq)?;
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT seq, text FROM deploy_log_chunks
                 WHERE deployment_id = ?1 AND (?2 IS NULL OR seq > ?2) ORDER BY seq ASC",
            )
            .context("prepare get_log_chunks_after")?;
        let chunks = stmt
            .query_map(params![dep_id, after], |row| {
                Ok((i64_to_u64(0, row.get(0)?)?, row.get::<_, String>(1)?))
            })
            .context("query get_log_chunks_after")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect get_log_chunks_after")?;
        drop(stmt);
        drop(conn);
        Ok(chunks)
    }

    /// Read all switch log chunks concatenated in sequence order.
    ///
    /// # Errors
    /// Returns an error if `deployment_id` overflows `i64` or the query fails.
    pub fn get_log_text(&self, deployment_id: u64) -> anyhow::Result<String> {
        let chunks = self.get_log_chunks_after(deployment_id, None)?;
        let total_len: usize = chunks.iter().map(|(_, s)| s.len()).sum();
        let mut out = String::with_capacity(total_len);
        for (_, chunk) in chunks {
            out.push_str(&chunk);
        }
        Ok(out)
    }
}
