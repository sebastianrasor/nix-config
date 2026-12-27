//! Typed journal entries and bounded audit summary formatting.

use std::collections::HashSet;
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tier2::{ProposedAction, Tier2Verdict};
use crate::{
    Severity, datetime_from_unix_secs, format_local_time, normalize_whitespace,
    truncate_utf8_bytes, truncate_with_ellipsis, unix_secs,
};

pub const DEFAULT_AUDIT_JOURNAL_MAX_BYTES: usize = 32_768;

/// Shared fields recorded for `tier2_escalation` and `deep_audit` journal entries.
#[derive(Debug, Clone, Serialize)]
pub struct VerdictJournal<'a> {
    pub alert: bool,
    pub severity: Severity,
    pub fingerprint: &'a str,
    pub title: &'a str,
    pub message: &'a str,
    pub evidence: &'a [String],
    pub conversation_id: &'a str,
    pub saved_transcript: Option<&'a str>,
    pub notified: bool,
    pub suggested_baseline_note: &'a str,
}

impl<'a> VerdictJournal<'a> {
    #[must_use]
    pub fn from_verdict(
        verdict: &'a Tier2Verdict,
        saved_transcript: Option<&'a str>,
        notified: bool,
    ) -> Self {
        Self {
            alert: verdict.alert,
            severity: verdict.severity,
            fingerprint: &verdict.fingerprint,
            title: &verdict.title,
            message: &verdict.message,
            evidence: &verdict.evidence,
            conversation_id: &verdict.conversation_id,
            saved_transcript,
            notified,
            suggested_baseline_note: &verdict.suggested_baseline_note,
        }
    }
}

/// Typed journal record written to SQLite.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum JournalEntry<'a> {
    Tier1Watch {
        reason: &'a str,
        note: &'a str,
        entities: &'a [String],
        events: Vec<JournalEventRef<'a>>,
    },
    Tier1Suppressed {
        reason: &'a str,
        entities: &'a [String],
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        in_flight: bool,
    },
    Tier1Error {
        event_count: usize,
        error: &'a str,
    },
    Tier2Escalation {
        tier1_reason: &'a str,
        proposed_actions: &'a [ProposedAction],
        #[serde(flatten)]
        verdict: VerdictJournal<'a>,
    },
    DeepAudit {
        #[serde(flatten)]
        verdict: VerdictJournal<'a>,
    },
    Tier2Error {
        tier1_reason: &'a str,
        error: &'a str,
    },
    BaselineLearned {
        fingerprint: &'a str,
        note: &'a str,
    },
    BaselineReview {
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

#[derive(Serialize)]
struct JournalRecord<'a> {
    ts: f64,
    #[serde(flatten)]
    entry: &'a JournalEntry<'a>,
}

impl JournalEntry<'_> {
    #[must_use]
    pub const fn source_name(&self) -> &'static str {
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

    /// Serialize this entry with `ts` and lexicographically sorted object keys.
    ///
    /// # Errors
    ///
    /// Returns `serde_json::Error` if serialization fails.
    pub fn to_sorted_json(&self, ts: DateTime<Utc>) -> Result<String, serde_json::Error> {
        let value = serde_json::to_value(JournalRecord {
            ts: unix_secs(ts),
            entry: self,
        })?;
        serde_json::to_string(&value)
    }
}

fn parse_ts(value: Option<&Value>) -> Option<DateTime<Utc>> {
    match value? {
        Value::Number(n) => n.as_f64().and_then(datetime_from_unix_secs),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(datetime_from_unix_secs),
        _ => None,
    }
}

fn deserialize_opt_ts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DateTime<Utc>>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(parse_ts(value.as_ref()))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct StoredEvent {
    entity_id: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct StoredVerdict {
    alert: bool,
    severity: Severity,
    notified: bool,
    fingerprint: String,
    title: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum StoredJournalKind {
    Tier1Watch {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        note: String,
        #[serde(default)]
        entities: Vec<String>,
        #[serde(default)]
        events: Option<Vec<StoredEvent>>,
    },
    Tier1Suppressed {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        entities: Vec<String>,
        #[serde(default)]
        in_flight: bool,
    },
    Tier1Error {
        #[serde(default)]
        event_count: Option<usize>,
        #[serde(default)]
        error: String,
    },
    Tier2Escalation(StoredVerdict),
    DeepAudit(StoredVerdict),
    Tier2Error {
        #[serde(default)]
        tier1_reason: String,
        #[serde(default)]
        error: String,
    },
    BaselineLearned {
        #[serde(default)]
        fingerprint: String,
        #[serde(default)]
        note: String,
    },
    BaselineReview {
        #[serde(default)]
        note_count: Option<usize>,
        #[serde(default)]
        notified: bool,
    },
}

#[derive(Deserialize)]
struct StoredJournalRow {
    #[serde(default, deserialize_with = "deserialize_opt_ts")]
    ts: Option<DateTime<Utc>>,
    #[serde(flatten)]
    kind: StoredJournalKind,
}

fn clean_refs(items: &[String]) -> Vec<&str> {
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}

fn fmt_opt_count(count: Option<usize>) -> String {
    count.map_or_else(|| "?".to_owned(), |n| n.to_string())
}

fn truncate_str(raw: &str, max_chars: usize) -> String {
    truncate_with_ellipsis(&normalize_whitespace(raw), max_chars)
}

fn preview_entities(entities: &[&str], max_items: usize) -> String {
    if entities.len() <= max_items {
        entities.join(", ")
    } else {
        format!(
            "{}, +{}",
            entities[..max_items].join(", "),
            entities.len() - max_items
        )
    }
}

fn format_tier1_watch(
    ts_str: &str,
    reason: &str,
    note: &str,
    raw_entities: &[String],
    events: Option<&[StoredEvent]>,
) -> String {
    let mut entities = clean_refs(raw_entities);
    if entities.is_empty()
        && let Some(ev_list) = events
    {
        let mut seen = HashSet::new();
        entities = ev_list
            .iter()
            .map(|ev| ev.entity_id.trim())
            .filter(|s| !s.is_empty() && seen.insert(*s))
            .collect();
    }
    let count = fmt_opt_count(events.map(<[StoredEvent]>::len));
    let mut out = format!(
        "- [{ts_str}] tier1_watch entities=[{}] events={count}",
        preview_entities(&entities, 6)
    );
    for (key, raw) in [("reason", reason), ("note", note)] {
        let val = truncate_str(raw, 200);
        if !val.is_empty() {
            let _ = write!(out, " {key}={val}");
        }
    }
    out
}

fn summarize_journal_line(raw_line: &str) -> String {
    let Ok(row) = serde_json::from_str::<StoredJournalRow>(raw_line) else {
        if let Ok(val) = serde_json::from_str::<Value>(raw_line)
            && let Some(map) = val.as_object()
        {
            let ts_str = parse_ts(map.get("ts")).map_or_else(
                || "?".to_owned(),
                |ts| format_local_time(ts, "%Y-%m-%d %H:%M"),
            );
            let source = map
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return format!(
                "- [{ts_str}] {source} {}",
                truncate_str(&val.to_string(), 220)
            );
        }
        return format!("- [raw] {}", truncate_str(raw_line, 240));
    };
    let ts_str = row.ts.map_or_else(
        || "?".to_owned(),
        |ts| format_local_time(ts, "%Y-%m-%d %H:%M"),
    );
    match row.kind {
        StoredJournalKind::Tier1Watch {
            reason,
            note,
            entities,
            events,
        } => format_tier1_watch(&ts_str, &reason, &note, &entities, events.as_deref()),
        StoredJournalKind::Tier1Suppressed {
            reason,
            entities,
            in_flight,
        } => {
            let tag = if in_flight { " (in_flight)" } else { "" };
            let mut out = format!(
                "- [{ts_str}] tier1_suppressed{tag} entities=[{}]",
                preview_entities(&clean_refs(&entities), 6)
            );
            let reason = truncate_str(&reason, 200);
            if !reason.is_empty() {
                let _ = write!(out, " reason={reason}");
            }
            out
        }
        StoredJournalKind::Tier1Error { event_count, error } => format!(
            "- [{ts_str}] tier1_error events={} error={}",
            fmt_opt_count(event_count),
            truncate_str(&error, 200)
        ),
        StoredJournalKind::Tier2Escalation(ref v) | StoredJournalKind::DeepAudit(ref v) => {
            let source_label = if matches!(row.kind, StoredJournalKind::Tier2Escalation(_)) {
                "tier2_escalation"
            } else {
                "deep_audit"
            };
            format!(
                "- [{ts_str}] {source_label} alert={} severity={} notified={} fp={} title={} msg={}",
                v.alert,
                v.severity,
                v.notified,
                truncate_str(&v.fingerprint, 80),
                truncate_str(&v.title, 120),
                truncate_str(&v.message, 220)
            )
        }
        StoredJournalKind::Tier2Error {
            tier1_reason,
            error,
        } => format!(
            "- [{ts_str}] tier2_error error={} tier1_reason={}",
            truncate_str(&error, 200),
            truncate_str(&tier1_reason, 160)
        ),
        StoredJournalKind::BaselineLearned { fingerprint, note } => format!(
            "- [{ts_str}] baseline_learned fp={} note={}",
            truncate_str(&fingerprint, 80),
            truncate_str(&note, 200)
        ),
        StoredJournalKind::BaselineReview {
            note_count,
            notified,
        } => format!(
            "- [{ts_str}] baseline_review notes={} notified={notified}",
            fmt_opt_count(note_count)
        ),
    }
}

/// Compact recent journal JSON lines into a bullet list fitting within `max_bytes`.
#[must_use]
pub fn summarize_audit_journal(lines: &[String], max_bytes: usize) -> String {
    if max_bytes == 0 || lines.is_empty() {
        return String::new();
    }
    let summaries: Vec<String> = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| summarize_journal_line(line))
        .collect();
    if summaries.is_empty() {
        return String::new();
    }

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
        let total = if kept_rev.is_empty() {
            header.len()
        } else {
            header.len() + 1 + used_bytes
        };
        if total <= max_bytes {
            let mut out = String::with_capacity(total);
            out.push_str(&header);
            for item in kept_rev.iter().rev() {
                out.push('\n');
                out.push_str(item);
            }
            return out;
        }
        let Some(dropped) = kept_rev.pop() else {
            return truncate_utf8_bytes(&header, max_bytes).to_owned();
        };
        used_bytes = used_bytes.saturating_sub(dropped.len() + usize::from(!kept_rev.is_empty()));
        omitted += 1;
    }
}
