//! SQLite WAL persistence for multi-process alert state, journal, clearances, and watchdog state.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, DirBuilder, File};
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

use crate::filter::EventKind;
use crate::{Severity, datetime_from_unix_secs, unix_secs};

fn from_unix(ts: f64) -> DateTime<Utc> {
    datetime_from_unix_secs(ts).unwrap_or(DateTime::UNIX_EPOCH)
}

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS active_alerts (
    fingerprint TEXT PRIMARY KEY,
    last_sent_ts REAL NOT NULL,
    severity TEXT NOT NULL,
    suggested_baseline_note TEXT NOT NULL,
    summary TEXT NOT NULL,
    title TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS pending_baseline_notes (
    fingerprint TEXT PRIMARY KEY,
    note TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS metadata (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS journal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts REAL NOT NULL,
    source TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_journal_ts ON journal(ts);
CREATE INDEX IF NOT EXISTS idx_journal_source_ts ON journal(source, ts);
CREATE TABLE IF NOT EXISTS benign_entity_cooldowns (
    entity_id TEXT PRIMARY KEY,
    expires_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS benign_clearance_notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    expires_at REAL NOT NULL,
    entities_json TEXT NOT NULL,
    note TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS watchdog_cooldowns (
    kind TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    last_emitted_ts REAL NOT NULL,
    PRIMARY KEY (kind, entity_id)
);
CREATE TABLE IF NOT EXISTS watchdog_high_humidity (
    entity_id TEXT PRIMARY KEY,
    since_ts REAL NOT NULL
);
";

/// Errors produced while opening or querying the SQLite monitor store.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unsupported database schema version {0} (max supported: 1)")]
    UnsupportedSchemaVersion(i64),
}

/// Persisted active alert cooldown record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAlertRecord {
    pub last_sent_at: DateTime<Utc>,
    pub severity: Severity,
    pub suggested_baseline_note: String,
    pub summary: String,
    pub title: String,
}

/// Persisted snapshot of [`crate::clearance::BenignClearanceTracker`] state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BenignClearanceSnapshot {
    pub entity_cooldowns: HashMap<String, DateTime<Utc>>,
    pub notes: Vec<(DateTime<Utc>, BTreeSet<String>, String)>,
}

/// Persisted snapshot of [`crate::watchdog::SyntheticWatchdog`] state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchdogSnapshot {
    pub last_emitted: HashMap<(EventKind, String), DateTime<Utc>>,
    pub high_humidity_since: HashMap<String, DateTime<Utc>>,
}

#[derive(Deserialize)]
struct LegacyAlertState {
    #[serde(default)]
    active_alerts: BTreeMap<String, LegacyActiveAlert>,
    #[serde(default)]
    last_reviewed_notes_hash: Option<String>,
    #[serde(default)]
    pending_baseline_notes: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct LegacyActiveAlert {
    #[serde(default)]
    last_sent_ts: f64,
    #[serde(default)]
    severity: String,
    #[serde(default)]
    suggested_baseline_note: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    title: String,
}

/// Multi-process-safe SQLite WAL store shared by `run`, `audit`, and `review-notes`.
#[derive(Clone)]
pub struct MonitorStore {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for MonitorStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonitorStore").finish_non_exhaustive()
    }
}

impl MonitorStore {
    fn init(conn: Connection, wal: bool) -> Result<Self, StorageError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        if wal {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > 1 {
            return Err(StorageError::UnsupportedSchemaVersion(version));
        }
        conn.execute_batch(SCHEMA_SQL)?;
        conn.pragma_update(None, "user_version", 1i64)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        f(&self.conn.lock().expect("sqlite mutex poisoned"))
    }

    fn with_tx<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let mut conn = self.conn.lock().expect("sqlite mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let res = f(&tx)?;
        tx.commit()?;
        drop(conn);
        Ok(res)
    }

    /// Open (or initialize) a WAL-mode SQLite database at `db_path`.
    ///
    /// # Errors
    /// Returns [`StorageError`] on directory creation, permission enforcement, or SQLite failure.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let db_path = db_path.as_ref();
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        let conn = Connection::open(db_path)?;
        fs::set_permissions(db_path, fs::Permissions::from_mode(0o600))?;
        Self::init(conn, true)
    }

    /// Open an in-memory SQLite store for unit tests.
    ///
    /// # Errors
    /// Returns [`StorageError`] if SQLite initialization fails.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        Self::init(Connection::open_in_memory()?, false)
    }

    /// Open `db_path` and perform a one-time idempotent import from legacy JSON/JSONL files.
    ///
    /// # Errors
    /// Returns [`StorageError`] if opening or migrating the store fails.
    pub fn open_with_legacy_migration(
        db_path: impl AsRef<Path>,
        legacy_state: Option<&Path>,
        legacy_journal: Option<&Path>,
    ) -> Result<Self, StorageError> {
        let store = Self::open(db_path)?;
        store.migrate_legacy_files(legacy_state, legacy_journal)?;
        Ok(store)
    }

    fn migrate_legacy_files(
        &self,
        legacy_state: Option<&Path>,
        legacy_journal: Option<&Path>,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            let migrated: Option<String> = tx
                .query_row(
                    "SELECT value FROM metadata WHERE key = 'legacy_migrated'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if migrated.is_some() {
                return Ok(());
            }
            let mut all_ok = true;
            if let Some(path) = legacy_state {
                match fs::read_to_string(path) {
                    Ok(raw) => match serde_json::from_str::<LegacyAlertState>(&raw) {
                        Ok(legacy) => {
                            for (fp, e) in legacy.active_alerts {
                                tx.execute(
                                    "INSERT OR IGNORE INTO active_alerts \
                                     (fingerprint, last_sent_ts, severity, suggested_baseline_note, summary, title) \
                                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                                    params![fp, e.last_sent_ts, e.severity, e.suggested_baseline_note, e.summary, e.title],
                                )?;
                            }
                            for (fp, note) in legacy.pending_baseline_notes {
                                tx.execute(
                                    "INSERT OR IGNORE INTO pending_baseline_notes (fingerprint, note) VALUES (?1, ?2)",
                                    params![fp, note],
                                )?;
                            }
                            if let Some(hash) = legacy.last_reviewed_notes_hash {
                                tx.execute(
                                    "INSERT OR IGNORE INTO metadata (key, value) VALUES ('last_reviewed_notes_hash', ?1)",
                                    params![hash],
                                )?;
                            }
                        }
                        Err(err) => {
                            all_ok = false;
                            warn!(path = %path.display(), error = %err, "Failed to parse legacy state file; will retry migration");
                        }
                    },
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        all_ok = false;
                        warn!(path = %path.display(), error = %err, "Failed to read legacy state file; will retry migration");
                    }
                }
            }
            if let Some(path) = legacy_journal {
                match File::open(path) {
                    Ok(file) => {
                        let mut stmt = tx.prepare(
                            "INSERT INTO journal (ts, source, payload) VALUES (?1, ?2, ?3)",
                        )?;
                        for line_res in BufReader::new(file).lines() {
                            let line = match line_res {
                                Ok(l) => l,
                                Err(err) => {
                                    all_ok = false;
                                    warn!(path = %path.display(), error = %err, "Failed reading legacy journal line; will retry migration");
                                    break;
                                }
                            };
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let (ts, source) = match serde_json::from_str::<Value>(trimmed) {
                                Ok(Value::Object(m)) => (
                                    m.get("ts").and_then(Value::as_f64).unwrap_or(0.0),
                                    m.get("source")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown")
                                        .to_owned(),
                                ),
                                _ => (0.0, "raw".to_owned()),
                            };
                            stmt.execute(params![ts, source, trimmed])?;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        all_ok = false;
                        warn!(path = %path.display(), error = %err, "Failed to open legacy journal file; will retry migration");
                    }
                }
            }
            if all_ok {
                tx.execute(
                    "INSERT OR REPLACE INTO metadata (key, value) VALUES ('legacy_migrated', '1')",
                    [],
                )?;
            }
            Ok(())
        })
    }

    /// Return fingerprints whose alert cooldown has not yet expired.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn active_fingerprints(
        &self,
        now: DateTime<Utc>,
        cooldown: Duration,
    ) -> Result<Vec<String>, StorageError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT fingerprint FROM active_alerts WHERE last_sent_ts > ?1 ORDER BY fingerprint",
            )?;
            let rows = stmt.query_map(params![unix_secs(now - cooldown)], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Fetch an active alert record by fingerprint.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn get_active_alert(
        &self,
        fingerprint: &str,
    ) -> Result<Option<ActiveAlertRecord>, StorageError> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT last_sent_ts, severity, suggested_baseline_note, summary, title \
                     FROM active_alerts WHERE fingerprint = ?1",
                    params![fingerprint],
                    |r| {
                        let sev: String = r.get(1)?;
                        Ok(ActiveAlertRecord {
                            last_sent_at: from_unix(r.get(0)?),
                            severity: Severity::parse_lossy(&sev, false),
                            suggested_baseline_note: r.get(2)?,
                            summary: r.get(3)?,
                            title: r.get(4)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Insert or update an active alert record and optional pending baseline note atomically.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite write failure.
    pub fn upsert_active_alert(
        &self,
        fingerprint: &str,
        record: &ActiveAlertRecord,
        safe_fp: Option<&str>,
        learned_note: Option<&str>,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO active_alerts \
                 (fingerprint, last_sent_ts, severity, suggested_baseline_note, summary, title) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    fingerprint,
                    unix_secs(record.last_sent_at),
                    record.severity.as_str(),
                    record.suggested_baseline_note,
                    record.summary,
                    record.title,
                ],
            )?;
            if let (Some(fp), Some(note)) = (safe_fp, learned_note)
                && !fp.is_empty()
                && !note.is_empty()
            {
                tx.execute(
                    "INSERT OR REPLACE INTO pending_baseline_notes (fingerprint, note) VALUES (?1, ?2)",
                    params![fp, note],
                )?;
            }
            Ok(())
        })
    }

    /// Look up the pending or active alert note without removing it.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite failure.
    pub fn peek_learned_baseline_note(
        &self,
        fingerprint: &str,
        safe_fp: &str,
    ) -> Result<Option<String>, StorageError> {
        self.with_conn(|conn| {
            let pending: Option<String> = conn
                .query_row(
                    "SELECT note FROM pending_baseline_notes WHERE fingerprint = ?1",
                    params![safe_fp],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(note) = pending
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                return Ok(Some(note));
            }
            let alert: Option<(String, String, String)> = conn
                .query_row(
                    "SELECT suggested_baseline_note, title, summary FROM active_alerts \
                     WHERE fingerprint = ?1 OR fingerprint = ?2 LIMIT 1",
                    params![safe_fp, fingerprint],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((suggested, title, summary)) = alert else {
                return Ok(None);
            };
            let (suggested, title, summary) = (suggested.trim(), title.trim(), summary.trim());
            Ok(Some(if !suggested.is_empty() {
                suggested.to_owned()
            } else if !title.is_empty() && !summary.is_empty() {
                format!("{title}: {summary}")
            } else if !title.is_empty() {
                title.to_owned()
            } else {
                summary.to_owned()
            }))
        })
    }

    /// Remove the pending baseline note and active alert cooldown for `fingerprint`/`safe_fp`.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite failure.
    pub fn clear_learned_baseline_note(
        &self,
        fingerprint: &str,
        safe_fp: &str,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute(
                "DELETE FROM active_alerts WHERE fingerprint = ?1 OR fingerprint = ?2",
                params![safe_fp, fingerprint],
            )?;
            tx.execute(
                "DELETE FROM pending_baseline_notes WHERE fingerprint = ?1 OR fingerprint = ?2",
                params![safe_fp, fingerprint],
            )?;
            Ok(())
        })
    }

    /// Read a key from the `metadata` table.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    /// Upsert a key/value pair into the `metadata` table.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite write failure.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
                params![key, value],
            )?;
            Ok(())
        })
    }

    /// Append a journal entry and prune oldest rows beyond `max_rows`.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite write failure.
    pub fn append_journal(
        &self,
        ts: DateTime<Utc>,
        source: &str,
        payload_json: &str,
        max_rows: usize,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO journal (ts, source, payload) VALUES (?1, ?2, ?3)",
                params![unix_secs(ts), source, payload_json],
            )?;
            if max_rows == 0 {
                tx.execute("DELETE FROM journal", [])?;
            } else {
                let max_i64 = i64::try_from(max_rows).unwrap_or(i64::MAX);
                tx.execute(
                    "DELETE FROM journal WHERE id <= \
                     COALESCE((SELECT id FROM journal ORDER BY id DESC LIMIT 1 OFFSET ?1), 0)",
                    params![max_i64],
                )?;
            }
            Ok(())
        })
    }

    /// Return the most recent `max_lines` journal payloads oldest-first.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn read_recent_journal(&self, max_lines: usize) -> Result<Vec<String>, StorageError> {
        if max_lines == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(max_lines).unwrap_or(i64::MAX);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT payload FROM (SELECT id, payload FROM journal ORDER BY id DESC LIMIT ?1) \
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![limit], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    /// Load non-expired benign clearances and notes from SQLite.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn load_benign_clearances(
        &self,
        now: DateTime<Utc>,
    ) -> Result<BenignClearanceSnapshot, StorageError> {
        let now_ts = unix_secs(now);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT entity_id, expires_at FROM benign_entity_cooldowns WHERE expires_at > ?1",
            )?;
            let entity_cooldowns = stmt
                .query_map(params![now_ts], |r| Ok((r.get(0)?, from_unix(r.get(1)?))))?
                .collect::<Result<HashMap<_, _>, _>>()?;
            let mut stmt = conn.prepare(
                "SELECT expires_at, entities_json, note FROM benign_clearance_notes \
                 WHERE expires_at > ?1 ORDER BY id ASC",
            )?;
            let notes = stmt
                .query_map(params![now_ts], |r| {
                    let json: String = r.get(1)?;
                    let entities = serde_json::from_str(&json).unwrap_or_else(|err| {
                        warn!(error = %err, "Ignoring corrupt entities_json in benign_clearance_notes");
                        BTreeSet::new()
                    });
                    Ok((from_unix(r.get(0)?), entities, r.get(2)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(BenignClearanceSnapshot {
                entity_cooldowns,
                notes,
            })
        })
    }

    /// Replace persisted benign clearance cooldowns and notes atomically.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite write or serialization failure.
    pub fn save_benign_clearances(
        &self,
        snapshot: &BenignClearanceSnapshot,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM benign_entity_cooldowns", [])?;
            let mut stmt = tx.prepare(
                "INSERT INTO benign_entity_cooldowns (entity_id, expires_at) VALUES (?1, ?2)",
            )?;
            for (eid, exp) in &snapshot.entity_cooldowns {
                stmt.execute(params![eid, unix_secs(*exp)])?;
            }
            drop(stmt);
            tx.execute("DELETE FROM benign_clearance_notes", [])?;
            let mut stmt = tx.prepare(
                "INSERT INTO benign_clearance_notes (expires_at, entities_json, note) VALUES (?1, ?2, ?3)",
            )?;
            for (exp, ents, note) in &snapshot.notes {
                stmt.execute(params![unix_secs(*exp), serde_json::to_string(ents)?, note])?;
            }
            Ok(())
        })
    }

    /// Load persisted synthetic watchdog cooldowns and humidity-dwell timestamps.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn load_watchdog_state(&self) -> Result<WatchdogSnapshot, StorageError> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT kind, entity_id, last_emitted_ts FROM watchdog_cooldowns")?;
            let last_emitted = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, f64>(2)?,
                    ))
                })?
                .filter_map(|res| match res {
                    Ok((k, eid, ts)) => match k.parse::<EventKind>() {
                        Ok(kind) => Some(Ok(((kind, eid), from_unix(ts)))),
                        Err(err) => {
                            warn!(entity_id = %eid, error = %err, "Ignoring corrupt event kind in watchdog_cooldowns");
                            None
                        }
                    },
                    Err(err) => Some(Err(err)),
                })
                .collect::<Result<HashMap<_, _>, _>>()?;
            let mut stmt =
                conn.prepare("SELECT entity_id, since_ts FROM watchdog_high_humidity")?;
            let high_humidity_since = stmt
                .query_map([], |r| Ok((r.get(0)?, from_unix(r.get(1)?))))?
                .collect::<Result<HashMap<_, _>, _>>()?;
            Ok(WatchdogSnapshot {
                last_emitted,
                high_humidity_since,
            })
        })
    }

    /// Replace persisted synthetic watchdog cooldowns and humidity-dwell timestamps atomically.
    ///
    /// # Errors
    /// Returns [`StorageError`] on SQLite write failure.
    pub fn save_watchdog_state(&self, snapshot: &WatchdogSnapshot) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM watchdog_cooldowns", [])?;
            let mut stmt = tx.prepare(
                "INSERT INTO watchdog_cooldowns (kind, entity_id, last_emitted_ts) VALUES (?1, ?2, ?3)",
            )?;
            for ((kind, eid), ts) in &snapshot.last_emitted {
                stmt.execute(params![kind.as_str(), eid, unix_secs(*ts)])?;
            }
            drop(stmt);
            tx.execute("DELETE FROM watchdog_high_humidity", [])?;
            let mut stmt = tx.prepare(
                "INSERT INTO watchdog_high_humidity (entity_id, since_ts) VALUES (?1, ?2)",
            )?;
            for (eid, ts) in &snapshot.high_humidity_since {
                stmt.execute(params![eid, unix_secs(*ts)])?;
            }
            Ok(())
        })
    }
}
