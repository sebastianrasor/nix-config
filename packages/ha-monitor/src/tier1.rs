//! Tier-1 local semantic watcher backed by llama.cpp OpenAI-compatible HTTP API.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tracing::warn;
use url::Url;

use crate::filter::{EventKind, SemanticEvent};
use crate::{
    append_url_path, build_http_client, format_bullets, format_local_time, format_str_list,
    json_scalar_to_str, truncate_chars,
};

const DEFAULT_MISSING_BASELINE: &str = "(No home baseline file found yet.)";

pub const SYSTEM_PROMPT_HEADER: &str = "\
You are Tier 1 of a two-tier Home Assistant anomaly monitor running continuously on local hardware.
Your job is to inspect each episode of state changes in context and decide:
- \"ignore\": ordinary, expected household operation (the default when there is a normal physical, device, or scheduled cause).
- \"log_watch\": ambiguous or mildly unusual — wait and see (auto-promotes to Tier 2 if the state persists or repeats).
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

/// Raw JSON schema keeping `reason` before `action` without requiring `preserve_order`.
pub const TIER1_JSON_SCHEMA: &str = r#"{"type":"object","properties":{"reason":{"type":"string"},"action":{"type":"string","enum":["ignore","log_watch","escalate"]},"note":{"type":"string"},"entities_of_interest":{"type":"array","maxItems":8,"items":{"type":"string"}}},"required":["reason","action","note","entities_of_interest"],"additionalProperties":false}"#;

static TIER1_SCHEMA_RAW: LazyLock<Box<RawValue>> =
    LazyLock::new(|| RawValue::from_string(TIER1_JSON_SCHEMA.to_owned()).expect("valid schema"));
static TIER1_RESPONSE_FORMAT: LazyLock<Box<RawValue>> = LazyLock::new(|| {
    RawValue::from_string(format!(
        r#"{{"type":"json_schema","json_schema":{{"name":"tier1_verdict","strict":true,"schema":{TIER1_JSON_SCHEMA}}}}}"#
    ))
    .expect("valid response_format")
});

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
    Http(reqwest::Error),
    #[error("Tier-1 HTTP error {status}: {body}")]
    HttpStatus { status: u16, body: String },
}

impl From<reqwest::Error> for Tier1Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.without_url())
    }
}

/// Valid Tier-1 triage actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

impl fmt::Display for Tier1Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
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

#[derive(Debug, Serialize)]
pub struct ChatMessagePayload {
    pub role: &'static str,
    pub content: String,
}

/// Request body sent to `/v1/chat/completions`.
#[derive(Debug, Serialize)]
pub struct Tier1ChatRequest {
    pub model: &'static str,
    pub messages: [ChatMessagePayload; 2],
    pub max_tokens: u32,
    pub reasoning_budget_tokens: u32,
    pub chat_template_kwargs: Value,
    pub response_format: &'static RawValue,
}

/// Return the Tier-1 JSON schema as a raw JSON slice preserving field order.
#[must_use]
pub fn tier1_json_schema() -> &'static RawValue {
    &TIER1_SCHEMA_RAW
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
                format!(" [{}]", ev.kind)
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

#[derive(Debug)]
struct BaselineCache {
    mtime: Option<SystemTime>,
    loaded: bool,
    content: String,
}

fn map_trimmed(map: &Map<String, Value>, key: &str) -> String {
    map.get(key)
        .filter(|v| !v.is_null())
        .map_or_else(String::new, |v| json_scalar_to_str(v).trim().to_owned())
}

/// Parse a `llama-server` response envelope, falling back to `log_watch` on malformed output.
#[must_use]
pub fn parse_response(body: &Value) -> Tier1Verdict {
    let fallback = |reason: &str, raw_text: &str, raw_content: String| Tier1Verdict {
        action: Tier1Action::LogWatch,
        reason: reason.to_owned(),
        note: truncate_chars(raw_text, 240).to_owned(),
        entities_of_interest: Vec::new(),
        raw_content,
    };
    let Some(content_val) = body.pointer("/choices/0/message/content") else {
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
    let Some(action_raw) = parsed.get("action").and_then(Value::as_str) else {
        return fallback(
            "Tier-1 JSON verdict missing 'action' field",
            &content,
            content.clone(),
        );
    };
    let action = Tier1Action::parse_lossy(action_raw);
    let entities_of_interest = parsed
        .get("entities_of_interest")
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .map(|item| json_scalar_to_str(item).into_owned())
                .collect()
        });
    Tier1Verdict {
        action,
        reason: map_trimmed(&parsed, "reason"),
        note: map_trimmed(&parsed, "note"),
        entities_of_interest,
        raw_content: content,
    }
}

/// Calls local `llama-server` with a KV-cache-friendly stable system prompt.
#[derive(Debug, Clone)]
pub struct Tier1Watcher {
    endpoint: Url,
    baseline_file: PathBuf,
    timeout: Duration,
    client: reqwest::Client,
    cache: Arc<Mutex<BaselineCache>>,
}

impl Tier1Watcher {
    /// Construct a watcher targeting `<llama_url>/v1/chat/completions`.
    ///
    /// # Errors
    ///
    /// Returns [`Tier1Error::Http`] if the underlying `reqwest::Client` fails to build.
    pub fn new(
        llama_url: &Url,
        baseline_file: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Result<Self, Tier1Error> {
        Ok(Self::with_client(
            llama_url,
            baseline_file,
            timeout,
            build_http_client()?,
        ))
    }

    #[must_use]
    pub fn with_client(
        llama_url: &Url,
        baseline_file: impl Into<PathBuf>,
        timeout: Duration,
        client: reqwest::Client,
    ) -> Self {
        Self {
            endpoint: append_url_path(llama_url, "/v1/chat/completions"),
            baseline_file: baseline_file.into(),
            timeout,
            client,
            cache: Arc::new(Mutex::new(BaselineCache {
                mtime: None,
                loaded: false,
                content: DEFAULT_MISSING_BASELINE.to_owned(),
            })),
        }
    }

    #[must_use]
    pub const fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// Load and mtime-cache `home-baseline.md` without blocking Tokio worker threads.
    #[must_use]
    pub async fn load_baseline(&self) -> String {
        let mut guard = self.cache.lock().await;
        let meta = match tokio::fs::metadata(&self.baseline_file).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if guard.loaded || guard.content != DEFAULT_MISSING_BASELINE {
                    guard.mtime = None;
                    guard.loaded = false;
                    DEFAULT_MISSING_BASELINE.clone_into(&mut guard.content);
                }
                return guard.content.clone();
            }
            Err(err) => {
                warn!(
                    path = %self.baseline_file.display(),
                    error = %err,
                    "Failed to stat home baseline file; keeping cached copy"
                );
                return guard.content.clone();
            }
        };
        let modified = meta.modified().ok();
        if !guard.loaded || modified.is_none() || guard.mtime != modified {
            match tokio::fs::read_to_string(&self.baseline_file).await {
                Ok(text) => {
                    text.trim().clone_into(&mut guard.content);
                    guard.mtime = modified;
                    guard.loaded = true;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    guard.mtime = None;
                    guard.loaded = false;
                    DEFAULT_MISSING_BASELINE.clone_into(&mut guard.content);
                }
                Err(err) => {
                    warn!(
                        path = %self.baseline_file.display(),
                        error = %err,
                        "Failed to read home baseline file; keeping cached copy"
                    );
                }
            }
        }
        guard.content.clone()
    }

    #[must_use]
    pub async fn build_payload(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        recent_episodes: &[String],
        active_alerts: &[String],
        recent_clearances: &[String],
    ) -> Tier1ChatRequest {
        let system_content = format!("{SYSTEM_PROMPT_HEADER}{}", self.load_baseline().await);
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
        Tier1ChatRequest {
            model: "local",
            messages: [
                ChatMessagePayload {
                    role: "system",
                    content: system_content,
                },
                ChatMessagePayload {
                    role: "user",
                    content: user_content,
                },
            ],
            max_tokens: 768,
            reasoning_budget_tokens: 256,
            chat_template_kwargs: json!({"enable_thinking": true}),
            response_format: &TIER1_RESPONSE_FORMAT,
        }
    }

    /// Evaluate an episode against the configured `llama-server` endpoint.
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
        let payload = self
            .build_payload(
                events,
                context_summary,
                recent_episodes,
                active_alerts,
                recent_clearances,
            )
            .await;
        let resp = self
            .client
            .post(self.endpoint.clone())
            .timeout(self.timeout.max(Duration::from_millis(1)))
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
        Ok(parse_response(&resp.json::<Value>().await?))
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
