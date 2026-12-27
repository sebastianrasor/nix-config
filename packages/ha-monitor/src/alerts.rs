//! Alert cooldown tracking, journal persistence, baseline suggestions, and webhook delivery.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::filter::SemanticEvent;
use crate::state::{format_local_time, is_truthy, py_value_to_str};
use crate::tier2::Tier2Verdict;
use crate::{
    entity_domain, lock_unpoisoned, normalize_whitespace, sort_json_value, truncate_chars,
    truncate_utf8_bytes, truncate_with_ellipsis, write_atomic,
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
}

// Fields are kept in alphabetical order so pretty JSON matches Python's `sort_keys=True`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AlertState {
    active_alerts: BTreeMap<String, ActiveAlert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reviewed_notes_hash: Option<String>,
    #[serde(default)]
    pending_baseline_notes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveAlert {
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

pub(crate) fn is_never_suppress_domain(entity_id: &str) -> bool {
    NEVER_SUPPRESS_DOMAINS.contains(&entity_domain(entity_id))
}

#[must_use]
pub fn severity_rank(severity: &str) -> u8 {
    match severity {
        "info" => 1,
        "warning" => 2,
        "critical" => 3,
        _ => 0,
    }
}

/// Tracks recent Tier-2 benign clearances to feed Tier-1 and stop repeat escalation storms.
#[derive(Debug, Clone)]
pub struct BenignClearanceTracker {
    pub cooldown_seconds: f64,
    pub context_ttl_seconds: f64,
    pub max_notes: usize,
    entity_cooldowns: HashMap<String, f64>,
    notes: Vec<(f64, BTreeSet<String>, String)>,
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
    }

    pub fn is_suppressed(
        &mut self,
        events: &[SemanticEvent],
        _entities_of_interest: &[String],
        now: f64,
    ) -> bool {
        self.prune(now);
        if events.is_empty() || events.iter().any(|ev| ev.urgent) {
            return false;
        }
        let event_entities: HashSet<&str> = events
            .iter()
            .filter(|ev| !ev.entity_id.is_empty())
            .map(|ev| ev.entity_id.as_str())
            .collect();
        !event_entities.is_empty()
            && event_entities.iter().all(|eid| {
                !is_never_suppress_domain(eid) && self.entity_cooldowns.contains_key(*eid)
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
pub type WebhookPostFn = Arc<dyn Fn(&str, &Value, f64) -> Result<u16, AlertError> + Send + Sync>;

/// Manages `state.json` cooldowns, `journal.jsonl` rotation, baseline notes, and webhook delivery.
pub struct AlertManager {
    pub state_file: PathBuf,
    pub journal_file: PathBuf,
    pub suggested_notes_file: PathBuf,
    pub webhook_url_file: PathBuf,
    pub baseline_file: Option<PathBuf>,
    pub cooldown_seconds: f64,
    pub action_ttl_seconds: f64,
    pub journal_max_bytes: u64,
    pub webhook_timeout_seconds: f64,
    client: reqwest::Client,
    post_fn: Option<WebhookPostFn>,
    state: Mutex<AlertState>,
}

impl std::fmt::Debug for AlertManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertManager")
            .field("state_file", &self.state_file)
            .field("journal_file", &self.journal_file)
            .field("cooldown_seconds", &self.cooldown_seconds)
            .finish_non_exhaustive()
    }
}

impl AlertManager {
    #[must_use]
    pub fn new(
        state_file: impl Into<PathBuf>,
        journal_file: impl Into<PathBuf>,
        suggested_notes_file: impl Into<PathBuf>,
        webhook_url_file: impl Into<PathBuf>,
        baseline_file: Option<PathBuf>,
        cooldown_seconds: f64,
        journal_max_bytes: u64,
    ) -> Self {
        let state_path = state_file.into();
        let initial_state = load_state(&state_path);
        Self {
            state_file: state_path,
            journal_file: journal_file.into(),
            suggested_notes_file: suggested_notes_file.into(),
            webhook_url_file: webhook_url_file.into(),
            baseline_file,
            cooldown_seconds,
            action_ttl_seconds: 1_800.0,
            journal_max_bytes,
            webhook_timeout_seconds: 15.0,
            client: reqwest::Client::new(),
            post_fn: None,
            state: Mutex::new(initial_state),
        }
    }

    #[must_use]
    pub fn with_post_fn(mut self, post_fn: WebhookPostFn) -> Self {
        self.post_fn = Some(post_fn);
        self
    }

    #[must_use]
    pub const fn with_action_ttl(mut self, ttl_seconds: f64) -> Self {
        self.action_ttl_seconds = ttl_seconds;
        self
    }

    fn save_state(&self, state: &AlertState) {
        if let Ok(json_text) = serde_json::to_string_pretty(state) {
            let _ = write_atomic(&self.state_file, format!("{json_text}\n").as_bytes(), None);
        }
    }

    #[must_use]
    pub fn active_fingerprints(&self, now: f64) -> Vec<String> {
        lock_unpoisoned(&self.state)
            .active_alerts
            .iter()
            .filter(|(_, entry)| now - entry.last_sent_ts < self.cooldown_seconds)
            .map(|(fp, _)| fp.clone())
            .collect()
    }

    pub fn append_journal(&self, entry: &Value) {
        let _guard = lock_unpoisoned(&self.state);
        if let Some(parent) = self.journal_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&self.journal_file)
            && meta.is_file()
            && meta.len() >= self.journal_max_bytes
        {
            let _ = fs::rename(
                &self.journal_file,
                self.journal_file.with_extension("jsonl.1"),
            );
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal_file)
        {
            let _ = writeln!(file, "{}", sort_json_value(entry));
        }
    }

    #[must_use]
    pub fn read_recent_journal(&self, max_lines: usize) -> String {
        let _guard = lock_unpoisoned(&self.state);
        if !self.journal_file.is_file() || max_lines == 0 {
            return String::new();
        }
        let Ok(text) = fs::read_to_string(&self.journal_file) else {
            return String::new();
        };
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(max_lines)..].join("\n")
    }

    #[must_use]
    pub fn read_audit_journal_summary(&self, max_lines: usize, max_bytes: usize) -> String {
        let lines: Vec<String> = {
            let _guard = lock_unpoisoned(&self.state);
            if !self.journal_file.is_file() || max_lines == 0 || max_bytes == 0 {
                return String::new();
            }
            let Ok(text) = fs::read_to_string(&self.journal_file) else {
                return String::new();
            };
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect()
        };
        if lines.is_empty() {
            return String::new();
        }
        let summaries: Vec<String> = lines[lines.len().saturating_sub(max_lines)..]
            .iter()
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
        let _guard = lock_unpoisoned(&self.state);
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
        let _guard = lock_unpoisoned(&self.state);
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
        lock_unpoisoned(&self.state)
            .last_reviewed_notes_hash
            .clone()
            .unwrap_or_default()
    }

    #[allow(clippy::significant_drop_tightening)]
    pub fn record_reviewed_notes_hash(&self, digest: &str) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.last_reviewed_notes_hash = Some(digest.to_owned());
        // Keep lock held across save_state to serialize state.json renames.
        self.save_state(&guard);
    }

    #[must_use]
    pub fn should_notify(&self, verdict: &Tier2Verdict, now: f64) -> bool {
        should_notify_unlocked(
            &lock_unpoisoned(&self.state),
            verdict,
            now,
            self.cooldown_seconds,
        )
    }

    /// Promote a fingerprint's saved baseline note into `home-baseline.md`.
    #[allow(clippy::significant_drop_tightening)]
    pub fn apply_learned_baseline(&self, fingerprint: &str) -> Option<String> {
        let baseline_path = self.baseline_file.as_ref()?;
        let safe_fp = sanitize_token_segment(fingerprint, 80);
        if safe_fp.is_empty() {
            return None;
        }

        let mut guard = lock_unpoisoned(&self.state);
        let note = guard
            .pending_baseline_notes
            .get(&safe_fp)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let entry = guard
                    .active_alerts
                    .get(&safe_fp)
                    .or_else(|| guard.active_alerts.get(fingerprint))?;
                let suggested = entry.suggested_baseline_note.trim();
                if !suggested.is_empty() {
                    return Some(suggested.to_owned());
                }
                let title = entry.title.trim();
                let summary = entry.summary.trim();
                Some(match (title.is_empty(), summary.is_empty()) {
                    (false, false) => format!("{title}: {summary}"),
                    (false, true) => title.to_owned(),
                    (true, _) => summary.to_owned(),
                })
            })
            .unwrap_or_default();

        let cleaned = normalize_whitespace(&note);
        if cleaned.is_empty() {
            return None;
        }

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

        guard.active_alerts.remove(&safe_fp);
        guard.active_alerts.remove(fingerprint);
        guard.pending_baseline_notes.remove(&safe_fp);
        self.save_state(&guard);
        Some(cleaned)
    }

    async fn post_webhook(&self, url: &str, payload: &Value) -> Result<u16, AlertError> {
        if let Some(post_fn) = &self.post_fn {
            return post_fn(url, payload, self.webhook_timeout_seconds);
        }
        let timeout = Duration::from_secs_f64(self.webhook_timeout_seconds.max(0.001));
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
    #[allow(clippy::significant_drop_tightening)]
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
            build_notification_actions(verdict, valid_entities, now, self.action_ttl_seconds);
        let payload = json!({
            "fingerprint": verdict.fingerprint,
            "severity": verdict.severity,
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
        let mut guard = lock_unpoisoned(&self.state);
        guard.active_alerts.insert(
            verdict.fingerprint.clone(),
            ActiveAlert {
                last_sent_ts: now,
                severity: verdict.severity.clone(),
                suggested_baseline_note: learned_note.clone(),
                summary: truncate_chars(&verdict.message, 240).to_owned(),
                title: verdict.title.clone(),
            },
        );
        if !safe_fp.is_empty() && !learned_note.is_empty() {
            guard.pending_baseline_notes.insert(safe_fp, learned_note);
        }
        self.save_state(&guard);
        Ok(true)
    }
}

fn load_state(path: &Path) -> AlertState {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn read_webhook_url(path: &Path) -> Option<String> {
    let url = fs::read_to_string(path).ok()?.trim().to_owned();
    (!url.is_empty()).then_some(url)
}

fn should_notify_unlocked(
    state: &AlertState,
    verdict: &Tier2Verdict,
    now: f64,
    cooldown_seconds: f64,
) -> bool {
    let new_rank = severity_rank(&verdict.severity);
    if !verdict.alert || new_rank == 0 {
        return false;
    }
    let Some(existing) = state.active_alerts.get(&verdict.fingerprint) else {
        return true;
    };
    new_rank > severity_rank(&existing.severity) || now - existing.last_sent_ts >= cooldown_seconds
}
