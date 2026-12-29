//! Alert cooldown tracking, baseline suggestions, notification actions, and webhook delivery.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use heck::ToTitleCase;
use serde::Serialize;
use tracing::warn;

use crate::config::MonitorConfig;
use crate::journal::{JournalEntry, summarize_audit_journal};
use crate::storage::{ActiveAlertRecord, MonitorStore, StorageError};
use crate::tier2::Tier2Verdict;
use crate::{
    Severity, entity_domain, normalize_whitespace, truncate_chars, truncate_with_ellipsis,
    write_atomic,
};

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
/// Maximum character length for mobile push notification summaries.
///
/// Android `BigTextStyle` notifications truncate around ~450 chars; keeping push summaries at or
/// below 300 chars keeps the full preview visible above action buttons while the full Markdown
/// report lives in Home Assistant's persistent notification panel.
pub const MAX_PUSH_SUMMARY_CHARS: usize = 300;

/// Errors returned when delivering webhooks or persisting alert state.
#[derive(Debug, thiserror::Error)]
pub enum AlertError {
    #[error("HTTP webhook error: {0}")]
    Http(reqwest::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
}

impl From<reqwest::Error> for AlertError {
    fn from(err: reqwest::Error) -> Self {
        // Strip the request URL so secret webhook bearer tokens never leak into logs.
        Self::Http(err.without_url())
    }
}

/// Home Assistant `mobile_app` actionable notification button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotificationAction {
    pub action: String,
    pub title: String,
}

#[derive(Serialize)]
struct WebhookPayload<'a> {
    fingerprint: &'a str,
    severity: Severity,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    notify_info: bool,
    title: &'a str,
    summary: &'a str,
    message: &'a str,
    evidence: &'a [String],
    actions: &'a [NotificationAction],
}

/// Build a concise plain-text mobile push preview from `summary`, falling back to `message`.
#[must_use]
pub fn build_push_summary(summary: &str, message: &str) -> String {
    let primary = summary
        .lines()
        .map(|line| normalize_whitespace(&line.replace("**", "").replace('`', "")))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let candidate = if primary.is_empty() {
        normalize_whitespace(&message.replace("**", "").replace('`', ""))
    } else {
        primary
    };
    truncate_with_ellipsis(&candidate, MAX_PUSH_SUMMARY_CHARS)
}

fn sanitize_token_segment(value: &str, max_len: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if c == '|' || c == '`' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join("_");
    truncate_chars(&collapsed, max_len).to_owned()
}

fn lock_file_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(".{name}.lock"))
}

fn has_matching_note(existing: &str, cleaned_note: &str) -> bool {
    existing.lines().any(|raw_line| {
        let Some(bullet) = raw_line.trim().strip_prefix("- ") else {
            return false;
        };
        let body = bullet
            .strip_prefix('`')
            .and_then(|rest| rest.split_once("`: "))
            .map_or(bullet, |(_, text)| text);
        normalize_whitespace(body) == cleaned_note
    })
}

/// Whether a dispatched alert notification includes the `Normal (Learn)` feedback button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearnButton {
    Include,
    Omit,
}

/// Build validated HA `mobile_app` notification actions (max 2 safe actions plus optional learn button).
#[must_use]
pub fn build_notification_actions(
    verdict: &Tier2Verdict,
    valid_entities: Option<&BTreeSet<String>>,
    now: DateTime<Utc>,
    ttl: Duration,
    learn_button: LearnButton,
) -> Vec<NotificationAction> {
    let mut actions = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let expires_at = (now + ttl).timestamp();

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
            let fallback = service.replace(['.', '_'], " ").to_title_case();
            truncate_chars(&fallback, MAX_ACTION_TITLE_LEN).clone_into(&mut title);
        }
        actions.push(NotificationAction {
            action: format!("HAMON|{service}|{entity_id}|{expires_at}"),
            title,
        });
    }

    if learn_button == LearnButton::Include {
        let safe_fp = sanitize_token_segment(&verdict.fingerprint, 80);
        if !safe_fp.is_empty() {
            actions.push(NotificationAction {
                action: format!("HAMON_LEARN|{safe_fp}"),
                title: "Normal (Learn)".to_owned(),
            });
        }
    }
    actions
}

/// Filesystem paths used by [`AlertManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertPaths {
    pub suggested_notes_file: PathBuf,
    pub webhook_url_file: PathBuf,
    pub baseline_file: Option<PathBuf>,
}

/// Timing and retention settings for [`AlertManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlertOptions {
    pub cooldown: Duration,
    pub action_ttl: Duration,
    pub max_journal_rows: usize,
    pub webhook_timeout: Duration,
}

impl Default for AlertOptions {
    fn default() -> Self {
        Self {
            cooldown: Duration::from_secs(21_600),
            action_ttl: Duration::from_mins(30),
            max_journal_rows: 10_000,
            webhook_timeout: Duration::from_secs(15),
        }
    }
}

struct AlertManagerInner {
    store: MonitorStore,
    paths: AlertPaths,
    options: AlertOptions,
    client: reqwest::Client,
    file_lock: Mutex<()>,
    dispatch_lock: tokio::sync::Mutex<()>,
}

/// Manages SQLite-backed alert cooldowns, journal persistence, baseline notes, and webhook delivery.
#[derive(Clone)]
pub struct AlertManager {
    inner: Arc<AlertManagerInner>,
}

impl std::fmt::Debug for AlertManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertManager")
            .field("paths", &self.inner.paths)
            .field("options", &self.inner.options)
            .finish_non_exhaustive()
    }
}

impl AlertManager {
    #[must_use]
    pub fn new(
        store: MonitorStore,
        paths: AlertPaths,
        client: reqwest::Client,
        options: AlertOptions,
    ) -> Self {
        Self {
            inner: Arc::new(AlertManagerInner {
                store,
                paths,
                options,
                client,
                file_lock: Mutex::new(()),
                dispatch_lock: tokio::sync::Mutex::new(()),
            }),
        }
    }

    #[must_use]
    pub fn from_config(
        config: &MonitorConfig,
        store: MonitorStore,
        client: reqwest::Client,
    ) -> Self {
        Self::new(
            store,
            AlertPaths {
                suggested_notes_file: config.suggested_notes_file(),
                webhook_url_file: config.notify_webhook_url_file.clone(),
                baseline_file: Some(config.baseline_file()),
            },
            client,
            AlertOptions {
                cooldown: config.alert_cooldown,
                max_journal_rows: config.journal_max_rows,
                ..AlertOptions::default()
            },
        )
    }

    #[must_use]
    pub fn store(&self) -> &MonitorStore {
        &self.inner.store
    }

    #[must_use]
    pub fn active_fingerprints(&self, now: DateTime<Utc>) -> Vec<String> {
        self.inner
            .store
            .active_fingerprints(now, self.inner.options.cooldown)
            .unwrap_or_else(|err| {
                warn!(error = %err, "Failed to read active fingerprints from store");
                Vec::new()
            })
    }

    pub fn append_journal_entry(&self, ts: DateTime<Utc>, entry: &JournalEntry<'_>) {
        match entry.to_sorted_json(ts) {
            Ok(payload) => {
                if let Err(err) = self.inner.store.append_journal(
                    ts,
                    entry.source_name(),
                    &payload,
                    self.inner.options.max_journal_rows,
                ) {
                    warn!(error = %err, source = entry.source_name(), "Failed to append journal row");
                }
            }
            Err(err) => {
                warn!(error = %err, source = entry.source_name(), "Failed to serialize journal entry");
            }
        }
    }

    #[must_use]
    pub fn read_recent_journal(&self, max_lines: usize) -> String {
        self.inner.store.read_recent_journal(max_lines).map_or_else(
            |err| {
                warn!(error = %err, "Failed to read recent journal");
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
        let lines = match self.inner.store.read_recent_journal(max_lines) {
            Ok(rows) => rows,
            Err(err) => {
                warn!(error = %err, "Failed to read audit journal rows");
                return String::new();
            }
        };
        summarize_audit_journal(&lines, max_bytes)
    }

    fn locked_update_file(
        &self,
        path: &Path,
        build: impl FnOnce(&str) -> Option<String>,
    ) -> std::io::Result<bool> {
        let _guard = self.inner.file_lock.lock().expect("file mutex poisoned");
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_file_path(path))?;
        lock_file.lock()?;
        let (existing, existing_mode) = match fs::read_to_string(path) {
            Ok(text) => {
                let mode = fs::metadata(path)
                    .ok()
                    .map(|m| m.permissions().mode() & 0o777);
                (text, mode)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (String::new(), None),
            Err(err) => return Err(err),
        };
        let Some(chunk) = build(&existing) else {
            return Ok(false);
        };
        let mut updated = existing;
        updated.push_str(&chunk);
        write_atomic(path, updated.as_bytes(), existing_mode)?;
        Ok(true)
    }

    /// Record a suggested baseline note if non-empty and not already present.
    ///
    /// # Panics
    ///
    /// Panics if the internal file mutex is poisoned.
    pub fn record_baseline_note(&self, note: &str, fingerprint: &str) -> bool {
        let cleaned = normalize_whitespace(note);
        if cleaned.is_empty() {
            return false;
        }
        let safe_fp = sanitize_token_segment(fingerprint, 80);
        let fp_label = if safe_fp.is_empty() {
            "unknown"
        } else {
            safe_fp.as_str()
        };
        let path = &self.inner.paths.suggested_notes_file;
        match self.locked_update_file(path, |existing| {
            if has_matching_note(existing, &cleaned) {
                return None;
            }
            let header = if existing.is_empty() {
                "# Suggested Baseline Notes\n\n"
            } else {
                ""
            };
            Some(format!("{header}- `{fp_label}`: {cleaned}\n"))
        }) {
            Ok(written) => written,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed to record baseline note");
                false
            }
        }
    }

    /// Read bullet entries currently staged in `suggested-baseline-notes.md`.
    ///
    /// # Panics
    ///
    /// Panics if the internal file mutex is poisoned.
    #[must_use]
    pub fn read_suggested_notes(&self) -> Vec<String> {
        let _guard = self.inner.file_lock.lock().expect("file mutex poisoned");
        let path = &self.inner.paths.suggested_notes_file;
        let lock_file = match File::open(lock_file_path(path)) {
            Ok(f) => Some(f),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed to open notes lock file");
                None
            }
        };
        if let Some(ref f) = lock_file
            && let Err(err) = f.lock_shared()
        {
            warn!(path = %path.display(), error = %err, "Failed to lock notes file for reading");
        }
        match fs::read_to_string(path) {
            Ok(text) => text
                .lines()
                .map(str::trim)
                .filter(|line| line.starts_with("- "))
                .map(str::to_owned)
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed to read suggested baseline notes");
                Vec::new()
            }
        }
    }

    #[must_use]
    pub fn last_reviewed_notes_hash(&self) -> String {
        match self.inner.store.get_meta("last_reviewed_notes_hash") {
            Ok(opt) => opt.unwrap_or_default(),
            Err(err) => {
                warn!(error = %err, "Failed to read last reviewed notes hash");
                String::new()
            }
        }
    }

    pub fn record_reviewed_notes_hash(&self, digest: &str) {
        if let Err(err) = self
            .inner
            .store
            .set_meta("last_reviewed_notes_hash", digest)
        {
            warn!(error = %err, "Failed to persist reviewed notes hash");
        }
    }

    #[must_use]
    pub fn curator_conversation_project(&self) -> String {
        match self.inner.store.get_meta("curator_conversation_project") {
            Ok(opt) => opt.unwrap_or_default(),
            Err(err) => {
                warn!(error = %err, "Failed to read curator conversation project");
                String::new()
            }
        }
    }

    pub fn record_curator_conversation_project(&self, project: &str) {
        if let Err(err) = self
            .inner
            .store
            .set_meta("curator_conversation_project", project)
        {
            warn!(error = %err, "Failed to persist curator conversation project");
        }
    }

    #[must_use]
    pub fn audit_followup_conversation_project(&self) -> String {
        match self
            .inner
            .store
            .get_meta("audit_followup_conversation_project")
        {
            Ok(opt) => opt.unwrap_or_default(),
            Err(err) => {
                warn!(error = %err, "Failed to read audit follow-up conversation project");
                String::new()
            }
        }
    }

    pub fn record_audit_followup_conversation_project(&self, project: &str) {
        if let Err(err) = self
            .inner
            .store
            .set_meta("audit_followup_conversation_project", project)
        {
            warn!(error = %err, "Failed to persist audit follow-up conversation project");
        }
    }

    #[must_use]
    pub fn should_notify(&self, verdict: &Tier2Verdict, now: DateTime<Utc>) -> bool {
        if !verdict.alert || !verdict.severity.is_alertable() {
            return false;
        }
        let existing = match self.inner.store.get_active_alert(&verdict.fingerprint) {
            Ok(opt) => opt,
            Err(err) => {
                warn!(error = %err, fingerprint = %verdict.fingerprint, "Failed to query active alert");
                None
            }
        };
        existing.is_none_or(|entry| {
            verdict.severity > entry.severity
                || (now - entry.last_sent_at)
                    .to_std()
                    .is_ok_and(|elapsed| elapsed >= self.inner.options.cooldown)
        })
    }

    /// Promote a fingerprint's saved baseline note into `home-baseline.md`.
    ///
    /// Leaves the pending note in SQLite if appending to `home-baseline.md` fails.
    ///
    /// # Panics
    ///
    /// Panics if the internal file mutex is poisoned.
    #[must_use]
    pub fn apply_learned_baseline(&self, fingerprint: &str) -> Option<String> {
        let baseline_path = self.inner.paths.baseline_file.as_ref()?;
        let safe_fp = sanitize_token_segment(fingerprint, 80);
        if safe_fp.is_empty() {
            return None;
        }
        let note = match self
            .inner
            .store
            .peek_learned_baseline_note(fingerprint, &safe_fp)
        {
            Ok(Some(n)) => n,
            Ok(None) => return None,
            Err(err) => {
                warn!(error = %err, fingerprint, "Failed to look up learned baseline note");
                return None;
            }
        };
        let cleaned = normalize_whitespace(&note);
        if cleaned.is_empty() {
            return None;
        }
        if let Err(err) = self.locked_update_file(baseline_path, |existing| {
            if has_matching_note(existing, &cleaned) {
                return None;
            }
            let sep = if !existing.is_empty() && !existing.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let heading = if existing.contains("## Learned Patterns") {
                ""
            } else {
                "\n## Learned Patterns\n"
            };
            Some(format!("{sep}{heading}- `{safe_fp}`: {cleaned}\n"))
        }) {
            warn!(path = %baseline_path.display(), error = %err, "Failed to append learned baseline pattern");
            return None;
        }
        if let Err(err) = self
            .inner
            .store
            .clear_learned_baseline_note(fingerprint, &safe_fp)
        {
            warn!(error = %err, fingerprint, "Failed to clear learned baseline note after write");
        }
        Some(cleaned)
    }

    async fn post_webhook(
        &self,
        url: &str,
        payload: &WebhookPayload<'_>,
    ) -> Result<bool, AlertError> {
        let timeout = self
            .inner
            .options
            .webhook_timeout
            .max(Duration::from_millis(1));
        let resp = self
            .inner
            .client
            .post(url)
            .timeout(timeout)
            .json(payload)
            .send()
            .await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(true);
        }
        let body = resp.text().await.unwrap_or_default();
        let body_preview = truncate_chars(&body, 400);
        warn!(
            status = status.as_u16(),
            body = %body_preview,
            "Webhook returned non-2xx status"
        );
        Ok(false)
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
        let webhook_path = self.inner.paths.webhook_url_file.clone();
        let webhook_url = tokio::task::spawn_blocking(move || read_webhook_url(&webhook_path))
            .await
            .map_err(|err| AlertError::Io(std::io::Error::other(err)))?;
        let Some(webhook_url) = webhook_url else {
            warn!(
                path = %self.inner.paths.webhook_url_file.display(),
                "Webhook URL file missing or empty; skipping info nudge"
            );
            return Ok(false);
        };
        let push_summary = build_push_summary("", message);
        let payload = WebhookPayload {
            fingerprint,
            severity: Severity::Info,
            notify_info: true,
            title,
            summary: &push_summary,
            message,
            evidence: &[],
            actions: &[],
        };
        self.post_webhook(&webhook_url, &payload).await
    }

    /// Persist an active alert record in SQLite so cooldown tracking reflects delivery.
    ///
    /// # Errors
    ///
    /// Returns [`AlertError`] if the SQLite write fails.
    pub async fn record_alert_sent(
        &self,
        verdict: &Tier2Verdict,
        now: DateTime<Utc>,
        learn_button: LearnButton,
    ) -> Result<(), AlertError> {
        let push_summary = build_push_summary(&verdict.summary, &verdict.message);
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
            last_sent_at: now,
            severity: verdict.severity,
            suggested_baseline_note: learned_note.clone(),
            summary: truncate_chars(&push_summary, 240).to_owned(),
            title: verdict.title.clone(),
        };
        let store = self.inner.store.clone();
        let fp = verdict.fingerprint.clone();
        tokio::task::spawn_blocking(move || {
            let (pending_fp, pending_note) = match learn_button {
                LearnButton::Include => (
                    (!safe_fp.is_empty()).then_some(safe_fp.as_str()),
                    (!learned_note.is_empty()).then_some(learned_note.as_str()),
                ),
                LearnButton::Omit => (None, None),
            };
            store.upsert_active_alert(&fp, &record, pending_fp, pending_note)
        })
        .await
        .map_err(|err| AlertError::Io(std::io::Error::other(err)))??;
        Ok(())
    }

    /// Record any baseline note and deliver an alert webhook when cooldown rules permit.
    ///
    /// # Errors
    ///
    /// Returns [`AlertError`] if the HTTP webhook request or SQLite write fails.
    pub async fn dispatch(
        &self,
        verdict: &Tier2Verdict,
        now: DateTime<Utc>,
        valid_entities: Option<&BTreeSet<String>>,
        learn_button: LearnButton,
    ) -> Result<bool, AlertError> {
        if !verdict.suggested_baseline_note.is_empty() {
            let mgr = self.clone();
            let note = verdict.suggested_baseline_note.clone();
            let fp = verdict.fingerprint.clone();
            let _ = tokio::task::spawn_blocking(move || mgr.record_baseline_note(&note, &fp)).await;
        }
        let _dispatch_guard = self.inner.dispatch_lock.lock().await;
        let should_and_url = {
            let mgr = self.clone();
            let v = verdict.clone();
            tokio::task::spawn_blocking(move || {
                if !mgr.should_notify(&v, now) {
                    return None;
                }
                let url = read_webhook_url(&mgr.inner.paths.webhook_url_file);
                Some(url)
            })
            .await
            .map_err(|err| AlertError::Io(std::io::Error::other(err)))?
        };
        let Some(maybe_url) = should_and_url else {
            return Ok(false);
        };
        let Some(webhook_url) = maybe_url else {
            warn!(
                path = %self.inner.paths.webhook_url_file.display(),
                fingerprint = %verdict.fingerprint,
                "Webhook URL file missing or empty; skipping alert notification"
            );
            return Ok(false);
        };
        let actions = build_notification_actions(
            verdict,
            valid_entities,
            now,
            self.inner.options.action_ttl,
            learn_button,
        );
        let push_summary = build_push_summary(&verdict.summary, &verdict.message);
        let payload = WebhookPayload {
            fingerprint: &verdict.fingerprint,
            severity: verdict.severity,
            notify_info: false,
            title: &verdict.title,
            summary: &push_summary,
            message: &verdict.message,
            evidence: &verdict.evidence,
            actions: &actions,
        };
        if !self.post_webhook(&webhook_url, &payload).await? {
            return Ok(false);
        }
        self.record_alert_sent(verdict, now, learn_button).await?;
        Ok(true)
    }
}

fn read_webhook_url(path: &Path) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            warn!(path = %path.display(), error = %err, "Failed to read webhook URL file");
            None
        }
    }
}
