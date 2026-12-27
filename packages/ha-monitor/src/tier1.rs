//! Tier-1 local semantic watcher backed by llama.cpp OpenAI-compatible HTTP API.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::filter::{EventKind, SemanticEvent};
use crate::state::{format_local_time, py_value_to_str};
use crate::{format_bullets, format_str_list, lock_unpoisoned, truncate_chars};

pub const SYSTEM_PROMPT_HEADER: &str = "\
You are Tier 1 of a two-tier Home Assistant anomaly monitor running continuously on local hardware.
Your job is to inspect each episode of state changes in context and decide:
- \"ignore\": ordinary, expected household operation (the default when there is a normal physical, device, or scheduled cause).
- \"log_watch\": mildly unusual or worth noting in the daily audit, but NOT urgent enough to investigate now.
- \"escalate\": genuinely anomalous, contradictory, unexplained fault, safety concern, or unusual cross-domain pattern that warrants immediate Tier-2 investigation using HA history/logs.

Reasoning guidelines:
- Compare the episode against the Home Baseline below, climate `hvac_action` context (including `stopped_heating`/`stopped_cooling`), `[aka: ...]` entity registry circuit/room aliases, and \"Recently Cleared by Tier-2\".
- Separate autonomous, thermostatic, scheduled, or always-on behavior from human-driven activity:
  - Autonomous/thermostatic/scheduled behavior includes appliances regulating temperature or running built-in cycles (fridges/freezers cycling compressors or defrost heaters, HVAC ignition/heating/cooling/blower purges aligned with `hvac_action`), always-on servers/racks, robot vacuum dock charging/drying, scheduled feeders or dusk/dawn lighting, power-monitor branch/phase/total rollups and staggered updates, brief sensor/network reconnect blips, and indoor pet movement.
  - Because these run on their own physics or schedules regardless of sleep state, occupancy, or time of day, judge them by whether the behavior itself looks physically normal or faulty. In `reason`, cite the concrete physical or device cause — do not tie them to occupancy, sleep state, time of day, or boilerplate schedule labels.
- Judge human-driven activity (doors, locks, garage, interior lights, media, cooking, laundry) against occupancy and `sleep_state`:
  - Routine daytime/awake activity while home is \"ignore\", or \"log_watch\" for mildly unfamiliar non-safety changes.
  - Escalate genuine contradictions or safety/fault anomalies: exterior doors/locks/garage opening while `Asleep` or away, unexplained human-driven high-power loads while `Asleep` or away, water/smoke/gas/alarm faults, open windows fighting active HVAC, ajar fridge or exterior doors, runaway or stuck appliances, unexpected sustained `unavailable` on critical devices (beyond brief reconnect blips), unexempted flatlined sensors, or unexplained cross-domain anomalies.
- First write a concise one-sentence `reason`, then choose `action`, write a concise one-sentence `note`, and list up to 8 key entity IDs present in the episode in `entities_of_interest`. Return strictly valid JSON matching the schema.

## Home Baseline
";

static CHANNEL_THOUGHT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<\|channel>thought\b.*?<channel\|>").expect("valid channel thought regex")
});
static THINK_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<think>.*?</think>").expect("valid think tag regex"));
static FENCED_JSON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)```(?:json)?\s*(\{.*?\})\s*```").expect("valid fenced json regex")
});

/// Errors returned by Tier-1 HTTP requests.
#[derive(Debug, thiserror::Error)]
pub enum Tier1Error {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Tier-1 HTTP error {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("Tier-1 transport error: {0}")]
    Transport(String),
}

/// Valid Tier-1 triage actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier1Action {
    Ignore,
    LogWatch,
    Escalate,
}

impl Tier1Action {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::LogWatch => "log_watch",
            Self::Escalate => "escalate",
        }
    }

    #[must_use]
    pub fn parse_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ignore" => Self::Ignore,
            "escalate" => Self::Escalate,
            _ => Self::LogWatch,
        }
    }
}

/// Structured verdict produced by Tier-1 evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier1Verdict {
    pub action: Tier1Action,
    pub reason: String,
    pub note: String,
    pub entities_of_interest: Vec<String>,
    pub raw_content: String,
}

impl Tier1Verdict {
    pub(crate) fn label(&self) -> &str {
        if self.reason.is_empty() {
            &self.note
        } else {
            &self.reason
        }
    }
}

#[derive(Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    #[serde(default)]
    message: ChatMessage,
}

#[derive(Default, Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: Option<Value>,
}

/// Build the Tier-1 JSON schema with `reason` strictly preceding `action`.
#[must_use]
pub fn tier1_json_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "reason": {"type": "string"},
            "action": {
                "type": "string",
                "enum": ["ignore", "log_watch", "escalate"]
            },
            "note": {"type": "string"},
            "entities_of_interest": {
                "type": "array",
                "maxItems": 8,
                "items": {"type": "string"}
            }
        },
        "required": ["reason", "action", "note", "entities_of_interest"],
        "additionalProperties": false
    })
}

/// Extract a JSON object from model output, stripping thinking tags and markdown fences.
#[must_use]
pub fn extract_json_object(text: &str) -> Option<Map<String, Value>> {
    let without_channel = CHANNEL_THOUGHT_RE.replace_all(text, "");
    let stripped = THINK_TAG_RE.replace_all(&without_channel, "");
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parse_obj = |s: &str| match serde_json::from_str::<Value>(s) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    };
    parse_obj(trimmed)
        .or_else(|| {
            FENCED_JSON_RE
                .captures(trimmed)
                .and_then(|caps| caps.get(1))
                .and_then(|m| parse_obj(m.as_str()))
        })
        .or_else(|| {
            let start = trimmed.find('{')?;
            let end = trimmed.rfind('}')?;
            (end > start)
                .then(|| parse_obj(&trimmed[start..=end]))
                .flatten()
        })
}

/// Format deduplicated entity registry aliases for episode lines.
#[must_use]
pub fn format_aliases(friendly_name: &str, aliases: &[String], max_chars: usize) -> String {
    if aliases.is_empty() {
        return String::new();
    }
    let strip_suffix = [" Power", " Daily Energy"]
        .into_iter()
        .find(|suffix| friendly_name.ends_with(suffix))
        .unwrap_or("");
    let fn_lower = friendly_name.to_lowercase();
    let mut kept: Vec<String> = Vec::new();
    let mut kept_lower: Vec<String> = Vec::new();

    for raw in aliases {
        let mut candidate = raw.trim();
        if !strip_suffix.is_empty()
            && let Some(prefix) = candidate.strip_suffix(strip_suffix)
            && !prefix.is_empty()
        {
            candidate = prefix.trim();
        }
        if candidate.is_empty() {
            continue;
        }
        let cand_lower = candidate.to_lowercase();
        if fn_lower.contains(&cand_lower)
            || kept_lower.iter().any(|prev| prev.contains(&cand_lower))
        {
            continue;
        }
        if !kept.is_empty() {
            let joined_len = kept.iter().map(|s| s.chars().count()).sum::<usize>()
                + (kept.len() * 2)
                + candidate.chars().count();
            if joined_len > max_chars {
                continue;
            }
        }
        kept.push(candidate.to_owned());
        kept_lower.push(cand_lower);
    }
    kept.join("; ")
}

/// Format an episode's events for Tier-1 and Tier-2 prompts.
#[must_use]
pub fn format_episode(events: &[SemanticEvent]) -> String {
    events
        .iter()
        .map(|ev| {
            let ts_str = format_local_time(ev.timestamp, "%H:%M:%S");
            let tag = if ev.urgent { " [URGENT]" } else { "" };
            let kind_part = if ev.kind == EventKind::StateChange {
                String::new()
            } else {
                format!(" [{}]", ev.kind.as_str())
            };
            let alias_str = format_aliases(&ev.friendly_name, &ev.aliases, 120);
            let alias_part = if alias_str.is_empty() {
                String::new()
            } else {
                format!(" [aka: {alias_str}]")
            };
            format!(
                "- {ts_str}{tag}{kind_part} {}{alias_part} ({}): {}",
                ev.friendly_name, ev.entity_id, ev.detail
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Trait abstracting Tier-1 episode evaluation so daemon orchestration can be tested offline.
pub trait Tier1Evaluator: Send + Sync {
    fn evaluate(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        recent_episodes: &[String],
        active_alerts: &[String],
        recent_clearances: &[String],
    ) -> impl Future<Output = Result<Tier1Verdict, Tier1Error>> + Send;
}

type PostJsonFn = Arc<dyn Fn(&str, &Value, Duration) -> Result<Value, Tier1Error> + Send + Sync>;

#[derive(Debug)]
struct BaselineCache {
    mtime: Option<SystemTime>,
    content: String,
}

/// Calls local `llama-server` with a KV-cache-friendly stable system prompt.
pub struct Tier1Watcher {
    endpoint: String,
    baseline_file: PathBuf,
    timeout: Duration,
    client: reqwest::Client,
    post_fn: Option<PostJsonFn>,
    cache: Mutex<BaselineCache>,
}

impl std::fmt::Debug for Tier1Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tier1Watcher")
            .field("endpoint", &self.endpoint)
            .field("baseline_file", &self.baseline_file)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Tier1Watcher {
    fn create(
        llama_url: &str,
        baseline_file: impl Into<PathBuf>,
        timeout: Duration,
        client: reqwest::Client,
        post_fn: Option<PostJsonFn>,
    ) -> Self {
        Self {
            endpoint: format!("{}/v1/chat/completions", llama_url.trim_end_matches('/')),
            baseline_file: baseline_file.into(),
            timeout,
            client,
            post_fn,
            cache: Mutex::new(BaselineCache {
                mtime: None,
                content: "(No home baseline file found yet.)".to_owned(),
            }),
        }
    }

    /// Construct a watcher targeting `<llama_url>/v1/chat/completions`.
    ///
    /// # Errors
    ///
    /// Returns [`Tier1Error::Http`] if the underlying `reqwest::Client` fails to build.
    pub fn new(
        llama_url: &str,
        baseline_file: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Result<Self, Tier1Error> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self::create(
            llama_url,
            baseline_file,
            timeout,
            client,
            None,
        ))
    }

    /// Construct a watcher using a custom synchronous POST hook (for offline tests).
    #[must_use]
    pub fn with_post_fn(
        llama_url: &str,
        baseline_file: impl Into<PathBuf>,
        timeout: Duration,
        post_fn: impl Fn(&str, &Value, Duration) -> Result<Value, Tier1Error> + Send + Sync + 'static,
    ) -> Self {
        Self::create(
            llama_url,
            baseline_file,
            timeout,
            reqwest::Client::new(),
            Some(Arc::new(post_fn)),
        )
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Load and mtime-cache `home-baseline.md`.
    #[must_use]
    pub fn load_baseline(&self) -> String {
        let mut guard = lock_unpoisoned(&self.cache);
        let Ok(meta) = std::fs::metadata(&self.baseline_file) else {
            return guard.content.clone();
        };
        let modified = meta.modified().ok();
        if guard.mtime != modified
            && let Ok(text) = std::fs::read_to_string(&self.baseline_file)
        {
            text.trim().clone_into(&mut guard.content);
            guard.mtime = modified;
        }
        guard.content.clone()
    }

    /// Build the `/v1/chat/completions` JSON payload.
    #[must_use]
    pub fn build_payload(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        recent_episodes: &[String],
        active_alerts: &[String],
        recent_clearances: &[String],
    ) -> Value {
        let system_content = format!("{SYSTEM_PROMPT_HEADER}{}", self.load_baseline());
        let user_content = format!(
            "## Current Home Snapshot\n{context_summary}\n\n\
             ## Active Alerts\n{}\n\n\
             ## Recently Cleared by Tier-2 (Do Not Re-Escalate)\n{}\n\n\
             ## Recent Episode Summaries\n{}\n\n\
             ## Current Episode ({} events)\n{}",
            format_str_list(active_alerts, "none"),
            format_bullets(recent_clearances),
            format_bullets(recent_episodes),
            events.len(),
            format_episode(events)
        );
        json!({
            "model": "local",
            "messages": [
                {"role": "system", "content": system_content},
                {"role": "user", "content": user_content}
            ],
            "max_tokens": 768,
            "reasoning_budget_tokens": 256,
            "chat_template_kwargs": {"enable_thinking": true},
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "tier1_verdict",
                    "strict": true,
                    "schema": tier1_json_schema()
                }
            }
        })
    }

    /// Parse a `llama-server` response envelope into a [`Tier1Verdict`], falling back to
    /// `log_watch` on malformed envelopes or invalid JSON.
    #[must_use]
    pub fn parse_response(&self, body: &Value) -> Tier1Verdict {
        let fallback = |reason: &str, raw_text: &str, raw_content: String| Tier1Verdict {
            action: Tier1Action::LogWatch,
            reason: reason.to_owned(),
            note: truncate_chars(raw_text, 240).to_owned(),
            entities_of_interest: Vec::new(),
            raw_content,
        };
        let Ok(envelope) = ChatResponse::deserialize(body) else {
            return fallback(
                "Malformed llama-server response envelope",
                &body.to_string(),
                String::new(),
            );
        };
        let Some(content_val) = envelope
            .choices
            .first()
            .and_then(|choice| choice.message.content.as_ref())
        else {
            return fallback(
                "Malformed llama-server response envelope",
                &body.to_string(),
                String::new(),
            );
        };
        let content = match content_val {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let Some(parsed) = extract_json_object(&content) else {
            return fallback(
                "Failed to parse JSON verdict from Tier 1",
                &content,
                content.clone(),
            );
        };
        let field_trimmed = |key: &str| {
            parsed
                .get(key)
                .map_or_else(String::new, py_value_to_str)
                .trim()
                .to_owned()
        };
        Tier1Verdict {
            action: parsed
                .get("action")
                .and_then(Value::as_str)
                .map_or(Tier1Action::LogWatch, Tier1Action::parse_lossy),
            reason: field_trimmed("reason"),
            note: field_trimmed("note"),
            entities_of_interest: parsed
                .get("entities_of_interest")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(py_value_to_str).collect())
                .unwrap_or_default(),
            raw_content: content,
        }
    }

    /// Evaluate an episode against the configured `llama-server` endpoint (or injected test hook).
    ///
    /// # Errors
    ///
    /// Returns [`Tier1Error`] if the HTTP request fails or returns a non-2xx status.
    pub async fn evaluate(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        recent_episodes: &[String],
        active_alerts: &[String],
        recent_clearances: &[String],
    ) -> Result<Tier1Verdict, Tier1Error> {
        let payload = self.build_payload(
            events,
            context_summary,
            recent_episodes,
            active_alerts,
            recent_clearances,
        );
        let body = if let Some(post_fn) = &self.post_fn {
            post_fn(&self.endpoint, &payload, self.timeout)?
        } else {
            let timeout = self.timeout.max(Duration::from_millis(1));
            let resp = self
                .client
                .post(&self.endpoint)
                .timeout(timeout)
                .json(&payload)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(Tier1Error::HttpStatus {
                    status: status.as_u16(),
                    body: truncate_chars(&text, 400).to_owned(),
                });
            }
            resp.json::<Value>().await?
        };
        Ok(self.parse_response(&body))
    }
}

impl Tier1Evaluator for Tier1Watcher {
    async fn evaluate(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        recent_episodes: &[String],
        active_alerts: &[String],
        recent_clearances: &[String],
    ) -> Result<Tier1Verdict, Tier1Error> {
        Self::evaluate(
            self,
            events,
            context_summary,
            recent_episodes,
            active_alerts,
            recent_clearances,
        )
        .await
    }
}
