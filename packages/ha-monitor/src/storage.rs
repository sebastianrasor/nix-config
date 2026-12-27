//! SQLite WAL persistence for multi-process alert state, journal, clearances, and watchdog state.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

use crate::filter::EventKind;
use crate::{Severity, lock_unpoisoned};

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
}

/// Persisted active alert cooldown record.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveAlertRecord {
    pub last_sent_ts: f64,
    pub severity: Severity,
    pub suggested_baseline_note: String,
    pub summary: String,
    pub title: String,
}

/// Persisted snapshot of [`crate::alerts::BenignClearanceTracker`] state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenignClearanceSnapshot {
    pub entity_cooldowns: HashMap<String, f64>,
    pub notes: Vec<(f64, BTreeSet<String>, String)>,
}

/// Persisted snapshot of [`crate::watchdog::SyntheticWatchdog`] state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WatchdogSnapshot {
    pub last_emitted: HashMap<(EventKind, String), f64>,
    pub high_humidity_since: HashMap<String, f64>,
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

fn parse_event_kind(raw: &str) -> Option<EventKind> {
    match raw {
        "state_change" => Some(EventKind::StateChange),
        "dwell_exceeded" => Some(EventKind::DwellExceeded),
        "sensor_flatlined" => Some(EventKind::SensorFlatlined),
        _ => None,
    }
}

/// Thread-safe, multi-process-safe SQLite WAL store shared by `run`, `audit`, and `review-notes`.
///
/// Cloning is cheap and shares the underlying SQLite connection handle.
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
    fn configure_connection(conn: &Connection, wal: bool) -> Result<(), StorageError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        if wal {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        conn.pragma_update(None, "user_version", 1i64)?;
        Ok(())
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let conn = lock_unpoisoned(&self.conn);
        let res = f(&conn);
        drop(conn);
        res
    }

    fn with_tx<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let mut conn = lock_unpoisoned(&self.conn);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let res = f(&tx)?;
        tx.commit()?;
        drop(conn);
        Ok(res)
    }

    /// Open (or initialize) a WAL-mode SQLite database at `db_path`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if parent directories cannot be created or SQLite initialization fails.
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let db_path = db_path.as_ref();
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        Self::configure_connection(&conn, true)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Open an in-memory SQLite store for unit tests.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if SQLite initialization fails.
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        Self::configure_connection(&conn, false)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Open `db_path` and perform a one-time idempotent import from legacy `state.json` and
    /// `journal.jsonl` files if they exist.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if opening or migrating the SQLite store fails.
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
            let already_migrated: Option<String> = tx
                .query_row(
                    "SELECT value FROM metadata WHERE key = 'legacy_migrated'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if already_migrated.is_some() {
                return Ok(());
            }

            if let Some(state_path) = legacy_state
                && state_path.is_file()
            {
                if let Some(legacy) = fs::read_to_string(state_path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<LegacyAlertState>(&text).ok())
                {
                    for (fp, entry) in legacy.active_alerts {
                        tx.execute(
                            "INSERT OR IGNORE INTO active_alerts \
                             (fingerprint, last_sent_ts, severity, suggested_baseline_note, summary, title) \
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            params![
                                fp,
                                entry.last_sent_ts,
                                entry.severity,
                                entry.suggested_baseline_note,
                                entry.summary,
                                entry.title,
                            ],
                        )?;
                    }
                    for (fp, note) in legacy.pending_baseline_notes {
                        tx.execute(
                            "INSERT OR IGNORE INTO pending_baseline_notes (fingerprint, note) \
                             VALUES (?1, ?2)",
                            params![fp, note],
                        )?;
                    }
                    if let Some(hash) = legacy.last_reviewed_notes_hash {
                        tx.execute(
                            "INSERT OR IGNORE INTO metadata (key, value) \
                             VALUES ('last_reviewed_notes_hash', ?1)",
                            params![hash],
                        )?;
                    }
                } else {
                    warn!(
                        "Skipping unreadable legacy state file {}",
                        state_path.display()
                    );
                }
            }

            if let Some(journal_path) = legacy_journal
                && journal_path.is_file()
                && let Ok(text) = fs::read_to_string(journal_path)
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO journal (ts, source, payload) VALUES (?1, ?2, ?3)",
                )?;
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let (ts, source) = match serde_json::from_str::<Value>(trimmed) {
                        Ok(Value::Object(map)) => {
                            let ts = map.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
                            let source = map
                                .get("source")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            (ts, source)
                        }
                        _ => (0.0, "raw".to_owned()),
                    };
                    stmt.execute(params![ts, source, trimmed])?;
                }
            }

            tx.execute(
                "INSERT OR REPLACE INTO metadata (key, value) VALUES ('legacy_migrated', '1')",
                [],
            )?;
            Ok(())
        })
    }

    /// Return fingerprints whose alert cooldown has not yet expired.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn active_fingerprints(
        &self,
        now: f64,
        cooldown_seconds: f64,
    ) -> Result<Vec<String>, StorageError> {
        let cutoff = now - cooldown_seconds;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT fingerprint FROM active_alerts WHERE last_sent_ts > ?1 ORDER BY fingerprint",
            )?;
            let rows = stmt.query_map(params![cutoff], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Fetch an active alert record by fingerprint.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn get_active_alert(
        &self,
        fingerprint: &str,
    ) -> Result<Option<ActiveAlertRecord>, StorageError> {
        self.with_conn(|conn| {
            let record = conn
                .query_row(
                    "SELECT last_sent_ts, severity, suggested_baseline_note, summary, title \
                     FROM active_alerts WHERE fingerprint = ?1",
                    params![fingerprint],
                    |row| {
                        let sev_raw: String = row.get(1)?;
                        Ok(ActiveAlertRecord {
                            last_sent_ts: row.get(0)?,
                            severity: Severity::parse_lossy(&sev_raw, false),
                            suggested_baseline_note: row.get(2)?,
                            summary: row.get(3)?,
                            title: row.get(4)?,
                        })
                    },
                )
                .optional()?;
            Ok(record)
        })
    }

    /// Insert or update an active alert record and optional pending baseline note atomically.
    ///
    /// # Errors
    ///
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
                    record.last_sent_ts,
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

    /// Atomically pop the pending or active alert note for `fingerprint`/`safe_fp` and clear the
    /// active alert cooldown.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite failure.
    pub fn take_learned_baseline_note(
        &self,
        fingerprint: &str,
        safe_fp: &str,
    ) -> Result<Option<String>, StorageError> {
        self.with_tx(|tx| {
            let pending: Option<String> = tx
                .query_row(
                    "SELECT note FROM pending_baseline_notes WHERE fingerprint = ?1",
                    params![safe_fp],
                    |row| row.get(0),
                )
                .optional()?;

            let resolved = pending
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let alert = tx
                        .query_row(
                            "SELECT suggested_baseline_note, title, summary FROM active_alerts \
                             WHERE fingerprint = ?1 OR fingerprint = ?2 LIMIT 1",
                            params![safe_fp, fingerprint],
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                ))
                            },
                        )
                        .optional()
                        .ok()
                        .flatten()?;
                    let suggested = alert.0.trim();
                    if !suggested.is_empty() {
                        return Some(suggested.to_owned());
                    }
                    let title = alert.1.trim();
                    let summary = alert.2.trim();
                    Some(match (title.is_empty(), summary.is_empty()) {
                        (false, false) => format!("{title}: {summary}"),
                        (false, true) => title.to_owned(),
                        (true, _) => summary.to_owned(),
                    })
                });

            if resolved.is_some() {
                tx.execute(
                    "DELETE FROM active_alerts WHERE fingerprint = ?1 OR fingerprint = ?2",
                    params![safe_fp, fingerprint],
                )?;
                tx.execute(
                    "DELETE FROM pending_baseline_notes WHERE fingerprint = ?1 OR fingerprint = ?2",
                    params![safe_fp, fingerprint],
                )?;
            }
            Ok(resolved)
        })
    }

    /// Read a key from the `metadata` table.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StorageError> {
        self.with_conn(|conn| {
            let val = conn
                .query_row(
                    "SELECT value FROM metadata WHERE key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(val)
        })
    }

    /// Upsert a key/value pair into the `metadata` table.
    ///
    /// # Errors
    ///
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
    ///
    /// Returns [`StorageError`] on SQLite write failure.
    pub fn append_journal(
        &self,
        ts: f64,
        source: &str,
        payload_json: &str,
        max_rows: usize,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO journal (ts, source, payload) VALUES (?1, ?2, ?3)",
                params![ts, source, payload_json],
            )?;
            if max_rows > 0 {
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

    /// Return the most recent `max_lines` journal payloads in chronological (oldest-first) order.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn read_recent_journal(&self, max_lines: usize) -> Result<Vec<String>, StorageError> {
        if max_lines == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(max_lines).unwrap_or(i64::MAX);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT payload FROM (SELECT id, payload FROM journal ORDER BY id DESC LIMIT ?1) \
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![limit_i64], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// Load non-expired benign clearances and notes from SQLite.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn load_benign_clearances(
        &self,
        now: f64,
    ) -> Result<BenignClearanceSnapshot, StorageError> {
        self.with_conn(|conn| {
            let mut entity_cooldowns = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT entity_id, expires_at FROM benign_entity_cooldowns WHERE expires_at > ?1",
                )?;
                let rows = stmt.query_map(params![now], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                })?;
                for row in rows {
                    let (eid, exp) = row?;
                    entity_cooldowns.insert(eid, exp);
                }
            }
            let mut notes = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT expires_at, entities_json, note FROM benign_clearance_notes \
                     WHERE expires_at > ?1 ORDER BY id ASC",
                )?;
                let rows = stmt.query_map(params![now], |row| {
                    Ok((
                        row.get::<_, f64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                for row in rows {
                    let (exp, ents_json, note) = row?;
                    let ents: BTreeSet<String> =
                        serde_json::from_str(&ents_json).unwrap_or_default();
                    notes.push((exp, ents, note));
                }
            }
            Ok(BenignClearanceSnapshot {
                entity_cooldowns,
                notes,
            })
        })
    }

    /// Replace persisted benign clearance cooldowns and notes atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite write or serialization failure.
    pub fn save_benign_clearances(
        &self,
        snapshot: &BenignClearanceSnapshot,
    ) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM benign_entity_cooldowns", [])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO benign_entity_cooldowns (entity_id, expires_at) VALUES (?1, ?2)",
                )?;
                for (eid, exp) in &snapshot.entity_cooldowns {
                    stmt.execute(params![eid, exp])?;
                }
            }
            tx.execute("DELETE FROM benign_clearance_notes", [])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO benign_clearance_notes (expires_at, entities_json, note) \
                     VALUES (?1, ?2, ?3)",
                )?;
                for (exp, ents, note) in &snapshot.notes {
                    let ents_json = serde_json::to_string(ents)?;
                    stmt.execute(params![exp, ents_json, note])?;
                }
            }
            Ok(())
        })
    }

    /// Load persisted synthetic watchdog cooldowns and humidity-dwell timestamps.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite query failure.
    pub fn load_watchdog_state(&self) -> Result<WatchdogSnapshot, StorageError> {
        self.with_conn(|conn| {
            let mut last_emitted = HashMap::new();
            {
                let mut stmt = conn
                    .prepare("SELECT kind, entity_id, last_emitted_ts FROM watchdog_cooldowns")?;
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, f64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (kind_str, eid, ts) = row?;
                    if let Some(kind) = parse_event_kind(&kind_str) {
                        last_emitted.insert((kind, eid), ts);
                    }
                }
            }
            let mut high_humidity_since = HashMap::new();
            {
                let mut stmt =
                    conn.prepare("SELECT entity_id, since_ts FROM watchdog_high_humidity")?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                })?;
                for row in rows {
                    let (eid, ts) = row?;
                    high_humidity_since.insert(eid, ts);
                }
            }
            Ok(WatchdogSnapshot {
                last_emitted,
                high_humidity_since,
            })
        })
    }

    /// Replace persisted synthetic watchdog cooldowns and humidity-dwell timestamps atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] on SQLite write failure.
    pub fn save_watchdog_state(&self, snapshot: &WatchdogSnapshot) -> Result<(), StorageError> {
        self.with_tx(|tx| {
            tx.execute("DELETE FROM watchdog_cooldowns", [])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO watchdog_cooldowns (kind, entity_id, last_emitted_ts) \
                     VALUES (?1, ?2, ?3)",
                )?;
                for ((kind, eid), ts) in &snapshot.last_emitted {
                    stmt.execute(params![kind.as_str(), eid, ts])?;
                }
            }
            tx.execute("DELETE FROM watchdog_high_humidity", [])?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO watchdog_high_humidity (entity_id, since_ts) VALUES (?1, ?2)",
                )?;
                for (eid, ts) in &snapshot.high_humidity_since {
                    stmt.execute(params![eid, ts])?;
                }
            }
            Ok(())
        })
    }
}
