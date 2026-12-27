//! Alert cooldown tracking, journal persistence, baseline suggestions, and webhook delivery.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::filter::SemanticEvent;
use crate::state::{format_local_time, is_truthy, py_value_to_str};
use crate::storage::{ActiveAlertRecord, BenignClearanceSnapshot, MonitorStore, StorageError};
use crate::tier2::{ProposedAction, Tier2Verdict};
use crate::{
    Severity, entity_domain, lock_unpoisoned, normalize_whitespace, sort_json_value,
    truncate_chars, truncate_utf8_bytes, truncate_with_ellipsis,
};

pub const NEVER_SUPPRESS_DOMAINS: &[&str] = &["lock", "cover", "alarm_control_panel", "alert"];

pub const SAFE_REMEDIATION_SERVICES: &[&str] = &[
    "cover.close_cover",
    "lock.lock",
    "light.turn_off",
    "switch.turn_off",
    "fan.turn_off",
    "media_player.turn_off",
    "climate.turn_off",
    "vacuum.return_to_base",
];

pub const MAX_PROPOSED_ACTIONS: usize = 2;
pub const MAX_ACTION_TITLE_LEN: usize = 24;
pub const DEFAULT_AUDIT_JOURNAL_MAX_BYTES: usize = 32_768;

/// Errors returned when delivering webhooks or persisting alert state.
#[derive(Debug, thiserror::Error)]
pub enum AlertError {
    #[error("HTTP webhook error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Webhook transport error: {0}")]
    Transport(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
}

/// Typed journal record written to SQLite.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum JournalEntry<'a> {
    Tier1Watch {
        ts: f64,
        reason: &'a str,
        note: &'a str,
        entities: &'a [String],
        events: Vec<JournalEventRef<'a>>,
    },
    Tier1Suppressed {
        ts: f64,
        reason: &'a str,
        entities: &'a [String],
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        in_flight: bool,
    },
    Tier1Error {
        ts: f64,
        event_count: usize,
        error: &'a str,
    },
    Tier2Escalation {
        ts: f64,
        tier1_reason: &'a str,
        alert: bool,
        severity: Severity,
        fingerprint: &'a str,
        title: &'a str,
        message: &'a str,
        evidence: &'a [String],
        proposed_actions: &'a [ProposedAction],
        conversation_id: &'a str,
        saved_transcript: Option<&'a str>,
        notified: bool,
        suggested_baseline_note: &'a str,
    },
    DeepAudit {
        ts: f64,
        alert: bool,
        severity: Severity,
        fingerprint: &'a str,
        title: &'a str,
        message: &'a str,
        evidence: &'a [String],
        conversation_id: &'a str,
        saved_transcript: Option<&'a str>,
        notified: bool,
        suggested_baseline_note: &'a str,
    },
    Tier2Error {
        ts: f64,
        tier1_reason: &'a str,
        error: &'a str,
    },
    BaselineLearned {
        ts: f64,
        fingerprint: &'a str,
        note: &'a str,
    },
    BaselineReview {
        ts: f64,
        note_count: usize,
        conversation_id: &'a str,
        notified: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct JournalEventRef<'a> {
    pub entity_id: &'a str,
    pub kind: &'a str,
    pub detail: &'a str,
}

impl JournalEntry<'_> {
    const fn source_name(&self) -> &'static str {
        match self {
            Self::Tier1Watch { .. } => "tier1_watch",
            Self::Tier1Suppressed { .. } => "tier1_suppressed",
            Self::Tier1Error { .. } => "tier1_error",
            Self::Tier2Escalation { .. } => "tier2_escalation",
            Self::DeepAudit { .. } => "deep_audit",
            Self::Tier2Error { .. } => "tier2_error",
            Self::BaselineLearned { .. } => "baseline_learned",
            Self::BaselineReview { .. } => "baseline_review",
        }
    }

    const fn timestamp(&self) -> f64 {
        match self {
            Self::Tier1Watch { ts, .. }
            | Self::Tier1Suppressed { ts, .. }
            | Self::Tier1Error { ts, .. }
            | Self::Tier2Escalation { ts, .. }
            | Self::DeepAudit { ts, .. }
            | Self::Tier2Error { ts, .. }
            | Self::BaselineLearned { ts, .. }
            | Self::BaselineReview { ts, .. } => *ts,
        }
    }
}

pub(crate) fn is_never_suppress_domain(entity_id: &str) -> bool {
    NEVER_SUPPRESS_DOMAINS.contains(&entity_domain(entity_id))
}

/// Tracks recent Tier-2 benign clearances to feed Tier-1 and stop repeat escalation storms.
#[derive(Debug, Clone)]
pub struct BenignClearanceTracker {
    pub cooldown_seconds: f64,
    pub context_ttl_seconds: f64,
    pub max_notes: usize,
    entity_cooldowns: HashMap<String, f64>,
    notes: Vec<(f64, BTreeSet<String>, String)>,
    store: Option<MonitorStore>,
}

impl Default for BenignClearanceTracker {
    fn default() -> Self {
        Self::new(7_200.0, 21_600.0, 6)
    }
}

impl BenignClearanceTracker {
    #[must_use]
    pub fn new(cooldown_seconds: f64, context_ttl_seconds: f64, max_notes: usize) -> Self {
        Self {
            cooldown_seconds,
            context_ttl_seconds,
            max_notes,
            entity_cooldowns: HashMap::new(),
            notes: Vec::new(),
            store: None,
        }
    }

    /// Attach a SQLite store, loading non-expired clearances from disk so state survives restarts.
    #[must_use]
    pub fn with_store(mut self, store: MonitorStore, now: f64) -> Self {
        match store.load_benign_clearances(now) {
            Ok(snapshot) => {
                self.entity_cooldowns = snapshot.entity_cooldowns;
                self.notes = snapshot.notes;
                if self.notes.len() > self.max_notes {
                    let drop_count = self.notes.len() - self.max_notes;
                    self.notes.drain(0..drop_count);
                }
            }
            Err(err) => warn!("Failed to load persisted benign clearances: {err}"),
        }
        self.store = Some(store);
        self
    }

    #[must_use]
    pub fn snapshot(&self) -> BenignClearanceSnapshot {
        BenignClearanceSnapshot {
            entity_cooldowns: self.entity_cooldowns.clone(),
            notes: self.notes.clone(),
        }
    }

    fn persist(&self) {
        if let Some(store) = &self.store
            && let Err(err) = store.save_benign_clearances(&self.snapshot())
        {
            warn!("Failed to persist benign clearances: {err}");
        }
    }

    fn prune(&mut self, now: f64) {
        self.entity_cooldowns.retain(|_, exp| *exp > now);
        self.notes.retain(|(exp, _, _)| *exp > now);
    }

    pub fn record<I, S>(&mut self, entities: I, note: &str, now: f64)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.prune(now);
        let mut recorded_entities = BTreeSet::new();
        for eid in entities {
            let clean_eid = eid.as_ref().trim();
            if !clean_eid.contains('.') || is_never_suppress_domain(clean_eid) {
                continue;
            }
            self.entity_cooldowns
                .insert(clean_eid.to_owned(), now + self.cooldown_seconds);
            recorded_entities.insert(clean_eid.to_owned());
        }

        let cleaned_note = normalize_whitespace(note);
        if !cleaned_note.is_empty() {
            self.notes.retain(|(_, ents, existing)| {
                existing != &cleaned_note
                    && (recorded_entities.is_empty() || ents != &recorded_entities)
            });
            self.notes.push((
                now + self.context_ttl_seconds,
                recorded_entities,
                cleaned_note,
            ));
            if self.notes.len() > self.max_notes {
                let drop_count = self.notes.len() - self.max_notes;
                self.notes.drain(0..drop_count);
            }
        }
        self.persist();
    }

    pub fn is_suppressed(
        &mut self,
        events: &[SemanticEvent],
        _entities_of_interest: &[String],
        now: f64,
    ) -> bool {
        let has_urgent = events.iter().any(|ev| ev.urgent);
        let entities: Vec<String> = events
            .iter()
            .filter(|ev| !ev.entity_id.is_empty())
            .map(|ev| ev.entity_id.clone())
            .collect();
        self.is_suppressed_entities(has_urgent, &entities, now)
    }

    /// Check suppression directly from unique entity IDs and urgency flag without cloning events.
    pub fn is_suppressed_entities(
        &mut self,
        has_urgent: bool,
        entities: &[String],
        now: f64,
    ) -> bool {
        self.prune(now);
        if entities.is_empty() || has_urgent {
            return false;
        }
        entities.iter().all(|eid| {
            !eid.is_empty()
                && !is_never_suppress_domain(eid)
                && self.entity_cooldowns.contains_key(eid.as_str())
        })
    }

    pub fn active_notes(&mut self, now: f64) -> Vec<String> {
        self.prune(now);
        self.notes.iter().map(|(_, _, note)| note.clone()).collect()
    }
}

fn sanitize_token_segment(value: &str, max_len: usize) -> String {
    let collapsed = value
        .replace('|', "_")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_");
    truncate_chars(&collapsed, max_len).to_owned()
}

fn title_case(text: &str) -> String {
    let mut start_of_word = true;
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if start_of_word {
                out.extend(ch.to_uppercase());
            } else {
                out.extend(ch.to_lowercase());
            }
            start_of_word = false;
        } else {
            out.push(ch);
            start_of_word = true;
        }
    }
    out
}

fn action_entry(action: String, title: String) -> Map<String, Value> {
    let mut entry = Map::new();
    entry.insert("action".to_owned(), Value::String(action));
    entry.insert("title".to_owned(), Value::String(title));
    entry
}

/// Build validated HA `mobile_app` notification actions (max 2 safe actions + 1 learn button).
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn build_notification_actions(
    verdict: &Tier2Verdict,
    valid_entities: Option<&HashSet<String>>,
    now: f64,
    ttl_seconds: f64,
) -> Vec<Map<String, Value>> {
    let mut actions = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    #[allow(clippy::cast_possible_truncation)]
    let expires_at = (now + ttl_seconds) as i64;

    for proposed in &verdict.proposed_actions {
        if actions.len() >= MAX_PROPOSED_ACTIONS {
            break;
        }
        let service = proposed.service.trim();
        let entity_id = proposed.entity_id.trim();
        if !SAFE_REMEDIATION_SERVICES.contains(&service)
            || entity_id.is_empty()
            || entity_id.contains('|')
            || entity_id.chars().any(char::is_whitespace)
            || entity_domain(entity_id) != entity_domain(service)
            || valid_entities.is_some_and(|valid| !valid.contains(entity_id))
            || !seen.insert((service.to_owned(), entity_id.to_owned()))
        {
            continue;
        }
        let normalized_title = normalize_whitespace(&proposed.title);
        let mut title = truncate_chars(&normalized_title, MAX_ACTION_TITLE_LEN)
            .trim()
            .to_owned();
        if title.is_empty() {
            let fallback = title_case(&service.replace('_', " "));
            truncate_chars(&fallback, MAX_ACTION_TITLE_LEN).clone_into(&mut title);
        }
        actions.push(action_entry(
            format!("HAMON|{service}|{entity_id}|{expires_at}"),
            title,
        ));
    }

    let safe_fp = sanitize_token_segment(&verdict.fingerprint, 80);
    if !safe_fp.is_empty() && actions.len() < 3 {
        actions.push(action_entry(
            format!("HAMON_LEARN|{safe_fp}"),
            "Normal (Learn)".to_owned(),
        ));
    }
    actions
}

const fn py_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

fn truncate_str(raw: &str, max_chars: usize) -> String {
    truncate_with_ellipsis(&normalize_whitespace(raw), max_chars)
}

fn format_entity_preview(entities: &[&str], max_items: usize) -> String {
    if entities.len() <= max_items {
        return entities.join(", ");
    }
    format!(
        "{}, +{}",
        entities[..max_items].join(", "),
        entities.len() - max_items
    )
}

struct JournalRow<'a>(&'a Map<String, Value>);

impl<'a> JournalRow<'a> {
    fn trunc(&self, key: &str, max_chars: usize) -> String {
        let raw = self
            .0
            .get(key)
            .filter(|v| is_truthy(v))
            .map_or_else(String::new, py_value_to_str);
        truncate_str(&raw, max_chars)
    }

    fn raw_or(&self, key: &str, default: &str) -> String {
        self.0
            .get(key)
            .map_or_else(|| default.to_owned(), py_value_to_str)
    }

    fn flag(&self, key: &str) -> bool {
        self.0.get(key).is_some_and(is_truthy)
    }

    fn ts(&self) -> String {
        let parsed = match self.0.get("ts") {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            Some(Value::Bool(b)) => Some(f64::from(*b)),
            _ => None,
        };
        parsed.map_or_else(
            || "?".to_owned(),
            |val| format_local_time(val, "%Y-%m-%d %H:%M"),
        )
    }

    fn str_list(&self, key: &str) -> Vec<&'a str> {
        self.0
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect()
    }
}

fn summarize_tier1_watch(ts_str: &str, row: &JournalRow<'_>) -> String {
    let events = row.0.get("events").and_then(Value::as_array);
    let mut watch_entities = row.str_list("entities");
    if watch_entities.is_empty()
        && let Some(ev_list) = events
    {
        let mut seen = HashSet::new();
        for eid in ev_list
            .iter()
            .filter_map(|ev| ev.get("entity_id").and_then(Value::as_str).map(str::trim))
            .filter(|s| !s.is_empty())
        {
            if seen.insert(eid) {
                watch_entities.push(eid);
            }
        }
    }
    let event_count = events.map_or_else(|| "?".to_owned(), |arr| arr.len().to_string());
    let mut parts = vec![format!(
        "- [{ts_str}] tier1_watch entities=[{}] events={event_count}",
        format_entity_preview(&watch_entities, 6)
    )];
    for field in ["reason", "note"] {
        let val = row.trunc(field, 200);
        if !val.is_empty() {
            parts.push(format!("{field}={val}"));
        }
    }
    parts.join(" ")
}

fn summarize_journal_line(raw_line: &str) -> String {
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(raw_line) else {
        return format!("- [raw] {}", truncate_str(raw_line, 240));
    };
    let row = JournalRow(&entry);
    let ts_str = row.ts();
    let source = row.raw_or("source", "unknown");

    match source.as_str() {
        "tier1_watch" => summarize_tier1_watch(&ts_str, &row),
        "tier1_suppressed" => {
            let tag = if row.flag("in_flight") {
                " (in_flight)"
            } else {
                ""
            };
            let mut parts = vec![format!(
                "- [{ts_str}] tier1_suppressed{tag} entities=[{}]",
                format_entity_preview(&row.str_list("entities"), 6)
            )];
            let reason = row.trunc("reason", 200);
            if !reason.is_empty() {
                parts.push(format!("reason={reason}"));
            }
            parts.join(" ")
        }
        "tier1_error" => format!(
            "- [{ts_str}] tier1_error events={} error={}",
            row.raw_or("event_count", "?"),
            row.trunc("error", 200),
        ),
        "tier2_escalation" | "deep_audit" => format!(
            "- [{ts_str}] {source} alert={} severity={} notified={} fp={} title={} msg={}",
            py_bool(row.flag("alert")),
            row.raw_or("severity", "none"),
            py_bool(row.flag("notified")),
            row.trunc("fingerprint", 80),
            row.trunc("title", 120),
            row.trunc("message", 220),
        ),
        "tier2_error" => format!(
            "- [{ts_str}] tier2_error error={} tier1_reason={}",
            row.trunc("error", 200),
            row.trunc("tier1_reason", 160),
        ),
        "baseline_learned" => format!(
            "- [{ts_str}] baseline_learned fp={} note={}",
            row.trunc("fingerprint", 80),
            row.trunc("note", 200),
        ),
        "baseline_review" => format!(
            "- [{ts_str}] baseline_review notes={} notified={}",
            row.raw_or("note_count", "?"),
            py_bool(row.flag("notified")),
        ),
        _ => {
            let sorted = sort_json_value(&Value::Object(entry)).to_string();
            format!("- [{ts_str}] {source} {}", truncate_str(&sorted, 220))
        }
    }
}

/// Injectable webhook delivery callback returning HTTP status code.
pub type WebhookPostFn =
    Arc<dyn Fn(&str, &Value, Duration) -> Result<u16, AlertError> + Send + Sync>;

/// Manages SQLite-backed alert cooldowns, journal persistence, baseline notes, and webhook delivery.
pub struct AlertManager {
    store: MonitorStore,
    pub suggested_notes_file: PathBuf,
    pub webhook_url_file: PathBuf,
    pub baseline_file: Option<PathBuf>,
    pub cooldown: Duration,
    pub action_ttl: Duration,
    pub max_journal_rows: usize,
    pub webhook_timeout: Duration,
    client: reqwest::Client,
    post_fn: Option<WebhookPostFn>,
    file_lock: Mutex<()>,
}

impl std::fmt::Debug for AlertManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertManager")
            .field("suggested_notes_file", &self.suggested_notes_file)
            .field("cooldown", &self.cooldown)
            .field("max_journal_rows", &self.max_journal_rows)
            .finish_non_exhaustive()
    }
}

impl AlertManager {
    #[must_use]
    pub fn new(
        store: MonitorStore,
        suggested_notes_file: impl Into<PathBuf>,
        webhook_url_file: impl Into<PathBuf>,
        baseline_file: Option<PathBuf>,
        cooldown: Duration,
        max_journal_rows: usize,
    ) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            store,
            suggested_notes_file: suggested_notes_file.into(),
            webhook_url_file: webhook_url_file.into(),
            baseline_file,
            cooldown,
            action_ttl: Duration::from_mins(30),
            max_journal_rows,
            webhook_timeout: Duration::from_secs(15),
            client,
            post_fn: None,
            file_lock: Mutex::new(()),
        }
    }

    #[must_use]
    pub const fn store(&self) -> &MonitorStore {
        &self.store
    }

    #[must_use]
    pub fn with_post_fn(mut self, post_fn: WebhookPostFn) -> Self {
        self.post_fn = Some(post_fn);
        self
    }

    #[must_use]
    pub const fn with_action_ttl(mut self, ttl: Duration) -> Self {
        self.action_ttl = ttl;
        self
    }

    #[must_use]
    pub fn active_fingerprints(&self, now: f64) -> Vec<String> {
        self.store
            .active_fingerprints(now, self.cooldown.as_secs_f64())
            .unwrap_or_else(|err| {
                warn!("Failed to read active fingerprints from store: {err}");
                Vec::new()
            })
    }

    pub fn append_journal_entry(&self, entry: &JournalEntry<'_>) {
        match serde_json::to_string(entry) {
            Ok(payload) => {
                if let Err(err) = self.store.append_journal(
                    entry.timestamp(),
                    entry.source_name(),
                    &payload,
                    self.max_journal_rows,
                ) {
                    warn!("Failed to append journal row: {err}");
                }
            }
            Err(err) => warn!("Failed to serialize journal entry: {err}"),
        }
    }

    pub fn append_journal(&self, entry: &Value) {
        let ts = entry.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        let source = entry
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let payload = sort_json_value(entry).to_string();
        if let Err(err) = self
            .store
            .append_journal(ts, source, &payload, self.max_journal_rows)
        {
            warn!("Failed to append journal row: {err}");
        }
    }

    #[must_use]
    pub fn read_recent_journal(&self, max_lines: usize) -> String {
        self.store.read_recent_journal(max_lines).map_or_else(
            |err| {
                warn!("Failed to read recent journal: {err}");
                String::new()
            },
            |rows| rows.join("\n"),
        )
    }

    #[must_use]
    pub fn read_audit_journal_summary(&self, max_lines: usize, max_bytes: usize) -> String {
        if max_lines == 0 || max_bytes == 0 {
            return String::new();
        }
        let Ok(lines) = self.store.read_recent_journal(max_lines) else {
            return String::new();
        };
        if lines.is_empty() {
            return String::new();
        }
        let summaries: Vec<String> = lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| summarize_journal_line(line))
            .collect();
        let mut kept_rev: Vec<&str> = Vec::new();
        let mut used_bytes = 0usize;
        for item in summaries.iter().rev() {
            let sep = usize::from(!kept_rev.is_empty());
            if used_bytes + sep + item.len() > max_bytes {
                break;
            }
            kept_rev.push(item.as_str());
            used_bytes += sep + item.len();
        }

        let mut omitted = summaries.len() - kept_rev.len();
        if omitted == 0 {
            kept_rev.reverse();
            return kept_rev.join("\n");
        }
        loop {
            let header = format!("... ({omitted} older journal entries omitted to fit budget) ...");
            let candidate = if kept_rev.is_empty() {
                header.clone()
            } else {
                let mut text = header.clone();
                for item in kept_rev.iter().rev() {
                    text.push('\n');
                    text.push_str(item);
                }
                text
            };
            if candidate.len() <= max_bytes {
                return candidate;
            }
            if kept_rev.is_empty() {
                return truncate_utf8_bytes(&header, max_bytes).to_owned();
            }
            kept_rev.pop();
            omitted += 1;
        }
    }

    pub fn record_baseline_note(&self, note: &str, fingerprint: &str) -> bool {
        let cleaned = normalize_whitespace(note);
        if cleaned.is_empty() {
            return false;
        }
        let _guard = lock_unpoisoned(&self.file_lock);
        if let Some(parent) = self.suggested_notes_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let existing = fs::read_to_string(&self.suggested_notes_file).unwrap_or_default();
        if existing.contains(&cleaned) {
            return false;
        }
        let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.suggested_notes_file)
        else {
            return false;
        };
        if existing.is_empty() {
            let _ = write!(file, "# Suggested Baseline Notes\n\n");
        }
        let _ = writeln!(file, "- `{fingerprint}`: {cleaned}");
        true
    }

    #[must_use]
    pub fn read_suggested_notes(&self) -> Vec<String> {
        let _guard = lock_unpoisoned(&self.file_lock);
        fs::read_to_string(&self.suggested_notes_file)
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|line| line.starts_with("- "))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn last_reviewed_notes_hash(&self) -> String {
        self.store
            .get_meta("last_reviewed_notes_hash")
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub fn record_reviewed_notes_hash(&self, digest: &str) {
        if let Err(err) = self.store.set_meta("last_reviewed_notes_hash", digest) {
            warn!("Failed to persist reviewed notes hash: {err}");
        }
    }

    #[must_use]
    pub fn should_notify(&self, verdict: &Tier2Verdict, now: f64) -> bool {
        if !verdict.alert || !verdict.severity.is_alertable() {
            return false;
        }
        let existing = self
            .store
            .get_active_alert(&verdict.fingerprint)
            .ok()
            .flatten();
        existing.is_none_or(|entry| {
            verdict.severity > entry.severity
                || now - entry.last_sent_ts >= self.cooldown.as_secs_f64()
        })
    }

    /// Promote a fingerprint's saved baseline note into `home-baseline.md`.
    pub fn apply_learned_baseline(&self, fingerprint: &str) -> Option<String> {
        let baseline_path = self.baseline_file.as_ref()?;
        let safe_fp = sanitize_token_segment(fingerprint, 80);
        if safe_fp.is_empty() {
            return None;
        }

        let note = self
            .store
            .take_learned_baseline_note(fingerprint, &safe_fp)
            .ok()
            .flatten()?;
        let cleaned = normalize_whitespace(&note);
        if cleaned.is_empty() {
            return None;
        }

        let _guard = lock_unpoisoned(&self.file_lock);
        if let Some(parent) = baseline_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let existing = fs::read_to_string(baseline_path).unwrap_or_default();
        if !existing.contains(&cleaned)
            && let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(baseline_path)
        {
            if !existing.is_empty() && !existing.ends_with('\n') {
                let _ = writeln!(file);
            }
            if !existing.contains("## Learned Patterns") {
                let _ = writeln!(file, "\n## Learned Patterns");
            }
            let _ = writeln!(file, "- `{safe_fp}`: {cleaned}");
        }
        Some(cleaned)
    }

    async fn post_webhook(&self, url: &str, payload: &Value) -> Result<u16, AlertError> {
        if let Some(post_fn) = &self.post_fn {
            return post_fn(url, payload, self.webhook_timeout);
        }
        let timeout = self.webhook_timeout.max(Duration::from_millis(1));
        let resp = self
            .client
            .post(url)
            .timeout(timeout)
            .json(payload)
            .send()
            .await?;
        Ok(resp.status().as_u16())
    }

    /// Deliver an informational nudge notification (used after baseline curation).
    ///
    /// # Errors
    ///
    /// Returns [`AlertError`] if the HTTP request fails.
    pub async fn send_info_nudge(
        &self,
        fingerprint: &str,
        title: &str,
        message: &str,
    ) -> Result<bool, AlertError> {
        let Some(webhook_url) = read_webhook_url(&self.webhook_url_file) else {
            return Ok(false);
        };
        let payload = json!({
            "fingerprint": fingerprint,
            "severity": "info",
            "notify_info": true,
            "title": title,
            "message": message,
            "evidence": [],
            "actions": [],
        });
        Ok((200..300).contains(&self.post_webhook(&webhook_url, &payload).await?))
    }

    /// Record any baseline note and deliver an alert webhook when cooldown rules permit.
    ///
    /// # Errors
    ///
    /// Returns [`AlertError`] if the HTTP webhook request fails.
    pub async fn dispatch(
        &self,
        verdict: &Tier2Verdict,
        now: f64,
        valid_entities: Option<&HashSet<String>>,
    ) -> Result<bool, AlertError> {
        if !verdict.suggested_baseline_note.is_empty() {
            self.record_baseline_note(&verdict.suggested_baseline_note, &verdict.fingerprint);
        }
        if !self.should_notify(verdict, now) {
            return Ok(false);
        }
        let Some(webhook_url) = read_webhook_url(&self.webhook_url_file) else {
            return Ok(false);
        };
        let actions =
            build_notification_actions(verdict, valid_entities, now, self.action_ttl.as_secs_f64());
        let payload = json!({
            "fingerprint": verdict.fingerprint,
            "severity": verdict.severity.as_str(),
            "title": verdict.title,
            "message": verdict.message,
            "evidence": verdict.evidence,
            "actions": actions.into_iter().map(Value::Object).collect::<Vec<_>>(),
        });
        let status = self.post_webhook(&webhook_url, &payload).await?;
        if !(200..300).contains(&status) {
            return Ok(false);
        }
        let safe_fp = sanitize_token_segment(&verdict.fingerprint, 80);
        let learned_note = if verdict.suggested_baseline_note.trim().is_empty() {
            format!(
                "{}: {}",
                verdict.title,
                truncate_chars(&verdict.message, 160)
            )
            .trim_matches(|c: char| c == ':' || c.is_whitespace())
            .to_owned()
        } else {
            verdict.suggested_baseline_note.trim().to_owned()
        };
        let record = ActiveAlertRecord {
            last_sent_ts: now,
            severity: verdict.severity,
            suggested_baseline_note: learned_note.clone(),
            summary: truncate_chars(&verdict.message, 240).to_owned(),
            title: verdict.title.clone(),
        };
        self.store.upsert_active_alert(
            &verdict.fingerprint,
            &record,
            (!safe_fp.is_empty()).then_some(safe_fp.as_str()),
            (!learned_note.is_empty()).then_some(learned_note.as_str()),
        )?;
        Ok(true)
    }
}

fn read_webhook_url(path: &Path) -> Option<String> {
    let url = fs::read_to_string(path).ok()?.trim().to_owned();
    (!url.is_empty()).then_some(url)
}
