//! Tier-2 deep investigator invoking read-only headless Antigravity CLI (`agy -p`).

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use regex::Regex;
use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tracing::warn;

use crate::alerts::SAFE_REMEDIATION_SERVICES;
use crate::config::MonitorConfig;
use crate::filter::SemanticEvent;
use crate::ops::LiveAuditContext;
use crate::tier1::{Tier1Verdict, extract_json_object, format_episode};
use crate::{
    Severity, format_bullets, format_local_time, format_str_list, json_scalar_to_str,
    truncate_chars, truncate_utf8_bytes, write_atomic,
};

pub const READONLY_MCP_TOOLS: &[&str] = &[
    "ha_get_skill_guide",
    "ha_eval_template",
    "ha_get_state",
    "ha_get_entity",
    "ha_get_device",
    "ha_get_integration",
    "ha_list_floors_areas",
    "ha_list_services",
    "ha_search",
    "ha_get_history",
    "ha_get_logs",
    "ha_get_automation_traces",
    "ha_get_system_health",
    "ha_get_overview",
    "ha_get_camera_image",
    "ha_get_todo",
    "ha_get_app",
    "ha_get_hacs_info",
    "ha_get_zone",
    "ha_list_files",
    "ha_read_file",
    "ha_config_get_automation",
    "ha_config_get_script",
    "ha_config_get_scene",
    "ha_config_get_yaml",
    "ha_config_get_dashboard",
    "ha_config_get_category",
    "ha_config_get_label",
    "ha_config_get_calendar_events",
    "ha_config_list_helpers",
    "ha_config_list_groups",
    "ha_config_list_dashboard_resources",
];

pub const EAGER_MCP_TOOLS: &[&str] = &[
    "ha_eval_template",
    "ha_get_state",
    "ha_search",
    "ha_get_history",
    "ha_get_logs",
];

/// Linux `MAX_ARG_STRLEN` is 131,072 bytes per single argv string; stay well below it.
pub const MAX_ARGV_PROMPT_BYTES: usize = 96_000;

const TRUNCATION_NOTICE: &str = "\n\n[... prompt truncated to stay within OS argv size limit ...]";

static SAFE_FP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9._-]+").expect("valid fingerprint regex"));

/// Errors produced by Tier-2 MCP sync, subprocess execution, and verdict parsing.
#[derive(Debug, thiserror::Error)]
pub enum Tier2Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Tier-2 agy run failed: {0}")]
    AgyFailed(String),
    #[error("Tier-2 agy response did not contain valid structured JSON")]
    MissingStructuredJson,
    #[error("Subprocess timed out after {:.0}s", .0.as_secs_f64())]
    Timeout(Duration),
}

/// Safe remediation action proposed by Tier-2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedAction {
    pub title: String,
    pub service: String,
    pub entity_id: String,
}

/// Structured investigation or audit verdict from Tier-2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2Verdict {
    pub alert: bool,
    pub severity: Severity,
    pub fingerprint: String,
    pub title: String,
    pub summary: String,
    pub message: String,
    pub evidence: Vec<String>,
    pub suggested_baseline_note: String,
    pub proposed_actions: Vec<ProposedAction>,
    pub raw_status: String,
    pub conversation_id: String,
}

/// Captured subprocess output returned by [`CommandRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Async subprocess runner abstraction for testable Tier-2 and cleanup invocations.
pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
    ) -> impl Future<Output = Result<CommandOutput, Tier2Error>> + Send;
}

/// Default [`CommandRunner`] spawning each command in its own process group so timeouts and task
/// aborts terminate grandchildren safely.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessRunner;

struct ProcessGroupGuard {
    pgid: Option<Pid>,
    active: bool,
}

impl ProcessGroupGuard {
    fn new(child_pid: Option<u32>) -> Self {
        let pgid = child_pid
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        Self {
            pgid,
            active: pgid.is_some(),
        }
    }

    fn kill_now(&self) {
        if self.active
            && let Some(pgid) = self.pgid
        {
            let _ = kill_process_group(pgid, Signal::KILL);
        }
    }

    const fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

impl CommandRunner for ProcessRunner {
    async fn run(
        &self,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, Tier2Error> {
        let Some((program, rest)) = args.split_first() else {
            return Err(Tier2Error::AgyFailed("Empty command invocation".to_owned()));
        };
        let mut child = Command::new(program)
            .args(rest)
            .current_dir(cwd)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;

        let mut pg_guard = ProcessGroupGuard::new(child.id());
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let effective_timeout = timeout.max(Duration::from_millis(1));
        let wait_fut = async {
            let read_out = async {
                let mut buf = Vec::new();
                if let Some(ref mut r) = stdout {
                    r.read_to_end(&mut buf).await?;
                }
                Ok::<_, io::Error>(buf)
            };
            let read_err = async {
                let mut buf = Vec::new();
                if let Some(ref mut r) = stderr {
                    r.read_to_end(&mut buf).await?;
                }
                Ok::<_, io::Error>(buf)
            };
            tokio::try_join!(read_out, read_err, child.wait())
        };
        let Ok(res) = tokio::time::timeout(effective_timeout, wait_fut).await else {
            pg_guard.kill_now();
            let _ = child.start_kill();
            let _ = child.wait().await;
            pg_guard.disarm();
            return Err(Tier2Error::Timeout(timeout));
        };
        pg_guard.disarm();
        let (stdout_bytes, stderr_bytes, status) = res?;
        if let Some(sig) = status.signal() {
            warn!(program = %program, signal = sig, "Tier-2 subprocess terminated by signal");
        }
        Ok(CommandOutput {
            returncode: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

/// Trait abstracting Tier-2 invocations so daemon logic can be tested with async stubs.
pub trait Tier2Runner: Send + Sync {
    fn investigate_escalation(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        tier1_verdict: &Tier1Verdict,
        recent_episodes: &[String],
    ) -> impl Future<Output = Result<Tier2Verdict, Tier2Error>> + Send;

    fn run_deep_audit(
        &self,
        journal_excerpt: &str,
        active_alerts: &[String],
        live_context: Option<&LiveAuditContext>,
    ) -> impl Future<Output = Result<Tier2Verdict, Tier2Error>> + Send;

    fn run_baseline_review(
        &self,
        baseline_text: &str,
        suggested_notes: &[String],
        conversation_id: Option<&str>,
        model: &str,
    ) -> impl Future<Output = Result<(String, String), Tier2Error>> + Send;

    fn post_audit_followup(
        &self,
        verdict: &Tier2Verdict,
        conversation_id: Option<&str>,
        model: &str,
    ) -> impl Future<Output = Result<(String, String), Tier2Error>> + Send;
}

#[derive(Deserialize)]
struct AgyEnvelope {
    #[serde(default)]
    status: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    conversation_id: Option<Value>,
    #[serde(default)]
    structured_output: Option<Map<String, Value>>,
    #[serde(default)]
    response: Option<Value>,
}

fn opt_trimmed(value: Option<&Value>) -> String {
    value
        .filter(|v| !v.is_null())
        .map_or_else(String::new, |v| json_scalar_to_str(v).trim().to_owned())
}

fn map_trimmed(map: &Map<String, Value>, key: &str) -> String {
    opt_trimmed(map.get(key))
}

fn parse_agy_envelope(raw_stdout: &str, prefix: &str) -> Result<AgyEnvelope, Tier2Error> {
    let envelope: AgyEnvelope = serde_json::from_str(raw_stdout)?;
    let status = opt_trimmed(envelope.status.as_ref());
    if status != "SUCCESS" {
        let err = envelope.error.as_ref().map_or_else(
            || format!("agy exited with status='{status}'"),
            |v| json_scalar_to_str(v).into_owned(),
        );
        return Err(Tier2Error::AgyFailed(format!("{prefix}{err}")));
    }
    Ok(envelope)
}

fn cmd_failure_detail(out: &CommandOutput, max_chars: usize) -> &str {
    let detail = if out.stderr.is_empty() {
        &out.stdout
    } else {
        &out.stderr
    };
    truncate_chars(detail, max_chars)
}

/// Derive a read-only workspace `.agents/mcp_config.json` from global `ha-mcp` config.
///
/// # Errors
///
/// Returns [`Tier2Error`] if reading, parsing, or atomically writing the config fails.
pub fn sync_readonly_mcp_config(
    global_mcp_path: impl AsRef<Path>,
    workspace_mcp_path: impl AsRef<Path>,
) -> Result<bool, Tier2Error> {
    let global_mcp_path = global_mcp_path.as_ref();
    if global_mcp_path.as_os_str().is_empty() {
        return Ok(false);
    }
    let raw = match fs::read_to_string(global_mcp_path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(Tier2Error::Io(err)),
    };
    let global: Value = serde_json::from_str(&raw)?;
    let Some(source) = global
        .pointer("/mcpServers/ha-mcp")
        .and_then(Value::as_object)
    else {
        return Ok(false);
    };

    let mut ha_mcp = Map::new();
    for key in ["serverUrl", "url", "headers", "oauth", "timeoutSeconds"] {
        if let Some(val) = source.get(key) {
            ha_mcp.insert(key.to_owned(), val.clone());
        }
    }
    ha_mcp.insert("enabledTools".to_owned(), json!(READONLY_MCP_TOOLS));
    let eager_tools: BTreeMap<&str, Value> = EAGER_MCP_TOOLS
        .iter()
        .map(|&name| (name, json!({ "eager": true })))
        .collect();
    ha_mcp.insert("tools".to_owned(), json!(eager_tools));

    let payload = json!({ "mcpServers": { "ha-mcp": ha_mcp } });
    let serialized = format!("{}\n", serde_json::to_string_pretty(&payload)?);
    write_atomic(workspace_mcp_path, serialized.as_bytes(), Some(0o600))?;
    Ok(true)
}

/// Validate an Antigravity conversation ID so it cannot traverse paths or inject CLI flags.
#[must_use]
pub fn is_valid_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_alert_bool(value: Option<&Value>) -> Result<bool, Tier2Error> {
    match value {
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(Tier2Error::AgyFailed(format!(
                "Invalid boolean string for 'alert': '{other}'"
            ))),
        },
        _ => Err(Tier2Error::AgyFailed(
            "Missing or non-boolean 'alert' field in Tier-2 verdict".to_owned(),
        )),
    }
}

fn derived_fallback_fingerprint(
    title: &str,
    message: &str,
    evidence: &[String],
    conversation_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update([0]);
    hasher.update(message.as_bytes());
    hasher.update([0]);
    for item in evidence {
        hasher.update(item.as_bytes());
        hasher.update([0]);
    }
    hasher.update(conversation_id.as_bytes());
    let digest = hasher.finalize();
    let hex = format!("{digest:x}");
    format!("unlabeled_{}", &hex[..12])
}

/// Parse the JSON envelope printed by `agy -p --output-format json`.
///
/// # Errors
///
/// Returns [`Tier2Error`] if JSON is invalid, `status != "SUCCESS"`, `alert` is missing/invalid,
/// or no structured verdict object can be extracted.
pub fn parse_agy_output(raw_stdout: &str) -> Result<Tier2Verdict, Tier2Error> {
    let envelope = parse_agy_envelope(raw_stdout, "")?;
    let data = envelope
        .structured_output
        .or_else(|| extract_json_object(&opt_trimmed(envelope.response.as_ref())))
        .ok_or(Tier2Error::MissingStructuredJson)?;

    let alert = parse_alert_bool(data.get("alert"))?;
    let sev_raw = map_trimmed(&data, "severity");
    let mut severity =
        Severity::parse_lossy(if sev_raw.is_empty() { "none" } else { &sev_raw }, alert);
    if alert && !severity.is_alertable() {
        severity = Severity::Info;
    }
    let or_default = |key: &str, fallback: &str| {
        let val = map_trimmed(&data, key);
        if val.is_empty() {
            fallback.to_owned()
        } else {
            val
        }
    };
    let evidence: Vec<String> = data
        .get("evidence")
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .map(|v| json_scalar_to_str(v).into_owned())
                .collect()
        });
    let proposed_actions =
        data.get("proposed_actions")
            .and_then(Value::as_array)
            .map_or_default(|items| {
                items
                    .iter()
                    .filter_map(Value::as_object)
                    .filter_map(|obj| {
                        let (title, service, entity_id) = (
                            map_trimmed(obj, "title"),
                            map_trimmed(obj, "service"),
                            map_trimmed(obj, "entity_id"),
                        );
                        (!title.is_empty() && !service.is_empty() && !entity_id.is_empty())
                            .then_some(ProposedAction {
                                title,
                                service,
                                entity_id,
                            })
                    })
                    .collect()
            });

    let title = or_default("title", "Home Assistant Anomaly");
    let summary = map_trimmed(&data, "summary");
    let message = map_trimmed(&data, "message");
    let conversation_id = opt_trimmed(envelope.conversation_id.as_ref());
    let fingerprint = {
        let raw_fp = map_trimmed(&data, "fingerprint");
        if raw_fp.is_empty() {
            derived_fallback_fingerprint(&title, &message, &evidence, &conversation_id)
        } else {
            raw_fp
        }
    };

    Ok(Tier2Verdict {
        alert,
        severity,
        fingerprint,
        title,
        summary,
        message,
        evidence,
        suggested_baseline_note: map_trimmed(&data, "suggested_baseline_note"),
        proposed_actions,
        raw_status: "SUCCESS".to_owned(),
        conversation_id,
    })
}

/// Copy a benign Tier-2 transcript to disk, prune old copies, and remove it from `agy`'s sidebar.
pub async fn archive_and_clean_conversation(
    agy_bin: impl AsRef<Path>,
    conversation_id: &str,
    fingerprint: &str,
    transcripts_dir: impl AsRef<Path>,
    brain_dir: Option<&Path>,
    max_files: usize,
    runner: &impl CommandRunner,
) -> Option<PathBuf> {
    if !is_valid_conversation_id(conversation_id) {
        if !conversation_id.is_empty() {
            warn!(
                conversation_id,
                "Refusing to archive or clean invalid conversation_id"
            );
        }
        return None;
    }
    let transcripts_dir = transcripts_dir.as_ref();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base_brain = brain_dir.map(Path::to_path_buf).or_else(|| {
        home.as_ref()
            .map(|h| h.join(".gemini/antigravity-cli/brain"))
    });
    let src = base_brain.as_ref().map(|dir| {
        dir.join(conversation_id)
            .join(".system_generated/logs/transcript.jsonl")
    });

    let mut saved_path: Option<PathBuf> = None;
    if let Some(src) = src
        && src.is_file()
    {
        if let Err(err) = tokio::fs::create_dir_all(transcripts_dir).await {
            warn!(
                path = %transcripts_dir.display(),
                error = %err,
                "Failed to create transcripts dir"
            );
        } else {
            let replaced = SAFE_FP_RE.replace_all(fingerprint, "_");
            let trimmed_fp = truncate_chars(replaced.trim_matches('_'), 60);
            let safe_fp = if trimmed_fp.is_empty() {
                "tier2"
            } else {
                trimmed_fp
            };
            let stamp = Utc::now().format("%Y%m%d-%H%M%S");
            let dest = transcripts_dir.join(format!(
                "{stamp}-{safe_fp}-{}.jsonl",
                truncate_chars(conversation_id, 8)
            ));
            match tokio::fs::copy(&src, &dest).await {
                Ok(_) => {
                    saved_path = Some(dest);
                    prune_transcripts(transcripts_dir, max_files).await;
                }
                Err(err) => warn!(
                    src = %src.display(),
                    dest = %dest.display(),
                    error = %err,
                    "Failed to archive transcript"
                ),
            }
        }
    }

    let cwd = if transcripts_dir.is_dir() {
        transcripts_dir.to_path_buf()
    } else if let Some(h) = home {
        h
    } else {
        std::env::temp_dir()
    };
    let args = vec![
        agy_bin.as_ref().to_string_lossy().into_owned(),
        "conversations".to_owned(),
        "clean".to_owned(),
        "--yes".to_owned(),
        "--".to_owned(),
        conversation_id.to_owned(),
    ];
    match runner.run(&args, &cwd, Duration::from_secs(30)).await {
        Ok(res) if res.returncode != 0 => warn!(
            conversation_id,
            returncode = res.returncode,
            detail = %cmd_failure_detail(&res, 200),
            "Failed to clean benign conversation"
        ),
        Err(err) => warn!(
            conversation_id,
            error = %err,
            "Failed to clean benign conversation"
        ),
        Ok(_) => {}
    }
    saved_path
}

async fn prune_transcripts(transcripts_dir: &Path, max_files: usize) {
    let Ok(mut entries) = tokio::fs::read_dir(transcripts_dir).await else {
        return;
    };
    let mut files: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") && path.is_file() {
            let mtime = tokio::fs::metadata(&path)
                .await
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let name = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            files.push((mtime, name, path));
        }
    }
    if files.len() <= max_files {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, stale) in &files[..files.len() - max_files] {
        let _ = tokio::fs::remove_file(stale).await;
    }
}

/// Clamp `prompt` to at most `max_bytes` UTF-8 bytes without splitting a scalar value.
#[must_use]
pub fn clamp_prompt_bytes(prompt: &str, max_bytes: usize) -> String {
    if prompt.len() <= max_bytes {
        return prompt.to_owned();
    }
    if max_bytes <= TRUNCATION_NOTICE.len() {
        return truncate_utf8_bytes(TRUNCATION_NOTICE, max_bytes).to_owned();
    }
    let trimmed = truncate_utf8_bytes(prompt, max_bytes - TRUNCATION_NOTICE.len()).trim_end();
    format!("{trimmed}{TRUNCATION_NOTICE}")
}

const SECTION_TRUNCATION_NOTICE: &str = "\n[... section truncated to fit OS argv size limit ...]";

fn clamp_section_bytes(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    if budget <= SECTION_TRUNCATION_NOTICE.len() {
        return truncate_utf8_bytes(SECTION_TRUNCATION_NOTICE, budget).to_owned();
    }
    let trimmed = truncate_utf8_bytes(text, budget - SECTION_TRUNCATION_NOTICE.len()).trim_end();
    format!("{trimmed}{SECTION_TRUNCATION_NOTICE}")
}

fn is_missing_conversation_error(out: &CommandOutput) -> bool {
    let combined = format!("{}\n{}", out.stderr, out.stdout).to_ascii_lowercase();
    [
        "not found",
        "no such conversation",
        "does not exist",
        "unknown conversation",
        "invalid conversation",
        "stale conversation",
    ]
    .iter()
    .any(|needle| combined.contains(needle))
}

fn clamp_prompt_with_warn(prompt: &str) -> String {
    let safe = clamp_prompt_bytes(prompt, MAX_ARGV_PROMPT_BYTES);
    if safe != prompt {
        warn!(
            original_bytes = prompt.len(),
            truncated_bytes = safe.len(),
            "Truncated Tier-2 prompt for argv safety"
        );
    }
    safe
}

/// Runs isolated, read-only headless `agy -p` investigations.
#[derive(Debug, Clone)]
pub struct Tier2Investigator<R = ProcessRunner> {
    agy_bin: PathBuf,
    agy_project: Option<String>,
    workspace_dir: PathBuf,
    followup_workspace_dir: PathBuf,
    settings_file: PathBuf,
    schema_file: PathBuf,
    tier2_model: String,
    audit_model: String,
    timeout: Duration,
    audit_timeout: Duration,
    runner: R,
}

impl Tier2Investigator<ProcessRunner> {
    #[must_use]
    pub fn new(
        agy_bin: impl Into<PathBuf>,
        workspace_dir: impl Into<PathBuf>,
        settings_file: impl Into<PathBuf>,
        schema_file: impl Into<PathBuf>,
    ) -> Self {
        let workspace_dir = workspace_dir.into();
        Self {
            agy_bin: agy_bin.into(),
            agy_project: None,
            followup_workspace_dir: workspace_dir.clone(),
            workspace_dir,
            settings_file: settings_file.into(),
            schema_file: schema_file.into(),
            tier2_model: "gemini-4-neon-medium".to_owned(),
            audit_model: "gemini-4-neon-high".to_owned(),
            timeout: Duration::from_secs(180),
            audit_timeout: Duration::from_secs(600),
            runner: ProcessRunner,
        }
    }

    #[must_use]
    pub fn from_config(config: &MonitorConfig) -> Self {
        let mut inv = Self::new(
            config.agy_bin.clone(),
            config.workspace_dir(),
            config.monitor_settings_file(),
            config.verdict_schema_file(),
        )
        .with_followup_workspace_dir(config.followup_workspace_dir())
        .with_models(&config.tier2_model, &config.audit_model)
        .with_timeouts(config.tier2_timeout, config.audit_timeout);
        if let Some(project) = &config.agy_project {
            inv = inv.with_project(project);
        }
        inv
    }
}

impl<R> Tier2Investigator<R> {
    #[must_use]
    pub fn with_followup_workspace_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.followup_workspace_dir = dir.into();
        self
    }

    #[must_use]
    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        let trimmed = project.into().trim().to_owned();
        self.agy_project = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    #[must_use]
    pub fn with_models(
        mut self,
        tier2_model: impl Into<String>,
        audit_model: impl Into<String>,
    ) -> Self {
        self.tier2_model = tier2_model.into();
        self.audit_model = audit_model.into();
        self
    }

    #[must_use]
    pub const fn with_timeouts(mut self, timeout: Duration, audit_timeout: Duration) -> Self {
        self.timeout = timeout;
        self.audit_timeout = audit_timeout;
        self
    }

    #[must_use]
    pub fn with_runner<R2>(self, runner: R2) -> Tier2Investigator<R2> {
        Tier2Investigator {
            agy_bin: self.agy_bin,
            agy_project: self.agy_project,
            workspace_dir: self.workspace_dir,
            followup_workspace_dir: self.followup_workspace_dir,
            settings_file: self.settings_file,
            schema_file: self.schema_file,
            tier2_model: self.tier2_model,
            audit_model: self.audit_model,
            timeout: self.timeout,
            audit_timeout: self.audit_timeout,
            runner,
        }
    }

    fn build_agy_cmd(&self, prompt: &str, model: &str, timeout: Duration) -> Vec<String> {
        let mut cmd = vec![
            self.agy_bin.to_string_lossy().into_owned(),
            "-p".to_owned(),
            prompt.to_owned(),
            "--model".to_owned(),
            model.to_owned(),
            "--settings".to_owned(),
            self.settings_file.to_string_lossy().into_owned(),
            "--output-format".to_owned(),
            "json".to_owned(),
            "--print-timeout".to_owned(),
            format!("{}s", timeout.as_secs()),
        ];
        if let Some(project) = &self.agy_project {
            cmd.extend(["--project".to_owned(), project.clone()]);
        }
        cmd
    }
}

impl<R: CommandRunner> Tier2Investigator<R> {
    async fn invoke(
        &self,
        prompt: &str,
        model: &str,
        timeout: Option<Duration>,
    ) -> Result<Tier2Verdict, Tier2Error> {
        let effective_timeout = timeout.unwrap_or(self.timeout);
        let safe_prompt = clamp_prompt_with_warn(prompt);
        let mut cmd = self.build_agy_cmd(&safe_prompt, model, effective_timeout);
        cmd.extend([
            "--json-schema".to_owned(),
            self.schema_file.to_string_lossy().into_owned(),
        ]);
        let result = self
            .runner
            .run(
                &cmd,
                &self.workspace_dir,
                effective_timeout + Duration::from_secs(30),
            )
            .await?;
        if result.returncode != 0 {
            return Err(Tier2Error::AgyFailed(format!(
                "agy failed (rc={}): {}",
                result.returncode,
                cmd_failure_detail(&result, 400)
            )));
        }
        parse_agy_output(&result.stdout)
    }

    /// Investigate a Tier-1 escalation.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    pub async fn investigate_escalation(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        tier1_verdict: &Tier1Verdict,
        recent_episodes: &[String],
    ) -> Result<Tier2Verdict, Tier2Error> {
        let safe_services = SAFE_REMEDIATION_SERVICES.join(", ");
        let header = format!(
            "Investigate this Tier-1 Home Assistant escalation and determine whether it is a \
real anomaly worth alerting the homeowner about.\n\
First read `home-baseline.md` if needed, then verify using read-only ha-mcp tools \
(ha_get_history, ha_get_logs, ha_get_automation_traces, ha_config_get_automation, ha_eval_template, ha_get_state, \
ha_get_entity, ha_get_device). \
Only call strictly read-only ha-mcp tools (ha_get_*, ha_list_*, ha_search, ha_eval_template, ha_config_get_*, ha_config_list_*, ha_read_file); never call ha_manage_* or mutating tools (they are permission-denied and abort the run). \
If this turns out to be benign or expected, set alert=false, severity='none', \
proposed_actions=[], and propose a concise one-line `suggested_baseline_note` so Tier 1 stops escalating it (for autonomous, thermostatic, or scheduled systems, state them as state-independent — do NOT qualify them with 'while Asleep', 'while Awake', or time of day).\n\
In user-facing title, summary, and message text, refer to power circuits and devices by their human-recognizable alias or load name from home-baseline.md / the entity registry rather than bare clamp numbers (e.g., 'Kitchen GFCI / Peninsula circuit' instead of 'CT Clamp 3').\n\
Set `summary` to a concise plain-text mobile push preview (<=280 chars, no Markdown like `**` or backticks; empty when alert=false), and put the full Markdown report in `message` (rendered in Home Assistant's persistent notification panel).\n\
When alert=true, you may include up to 2 `proposed_actions` (short <=20 char `title`, \
`service`, and exact `entity_id`) ONLY from these safe-direction services when one-tap \
remediation directly helps: {safe_services}; otherwise use []. \
Also include a concise `suggested_baseline_note` describing the pattern in case the homeowner \
taps 'Normal (Learn)'.\n\n\
## Tier-1 Escalation\n\
- Reason: {}\n\
- Note: {}\n\
- Entities of interest: {}\n\n",
            tier1_verdict.reason,
            tier1_verdict.note,
            format_str_list(&tier1_verdict.entities_of_interest, "none listed"),
        );
        let episode_section = format!("## Episode Events\n{}\n", format_episode(events));
        let recent_raw = format_bullets(recent_episodes);
        let fixed_overhead = header.len()
            + episode_section.len()
            + "## Current Home Snapshot\n\n\n## Recent Episode Summaries\n\n\n".len();
        let remaining = MAX_ARGV_PROMPT_BYTES.saturating_sub(fixed_overhead);
        let recent_budget = remaining.min(recent_raw.len()).min(remaining / 3);
        let clamped_recent = clamp_section_bytes(&recent_raw, recent_budget);
        let ctx_budget = remaining.saturating_sub(clamped_recent.len());
        let clamped_ctx = clamp_section_bytes(context_summary, ctx_budget);
        let prompt = format!(
            "{header}## Current Home Snapshot\n{clamped_ctx}\n\n\
## Recent Episode Summaries\n{clamped_recent}\n\n\
{episode_section}"
        );
        self.invoke(&prompt, &self.tier2_model, None).await
    }

    /// Run the scheduled deep audit of the Home Assistant installation.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    pub async fn run_deep_audit(
        &self,
        journal_excerpt: &str,
        active_alerts: &[String],
        live_context: Option<&LiveAuditContext>,
    ) -> Result<Tier2Verdict, Tier2Error> {
        let safe_services = SAFE_REMEDIATION_SERVICES.join(", ");
        let excerpt = if journal_excerpt.is_empty() {
            "(empty)"
        } else {
            journal_excerpt
        };
        let raw_live_section = live_context
            .filter(|ctx| !ctx.context_summary.is_empty())
            .map_or_default(|ctx| {
                format!(
                    "\n## Live Daemon Snapshot (ws_connected={}, entities={})\n{}\n\n\
                     ## Active Tier-2 Benign Clearances\n{}\n",
                    ctx.ws_connected,
                    ctx.entity_count,
                    ctx.context_summary,
                    format_bullets(&ctx.active_clearances),
                )
            });
        let header = format!(
            "Run the scheduled deep audit of the Home Assistant installation.\n\
Read `home-baseline.md`, inspect `ha_get_logs(source='system')`, \
`ha_get_logs(source='error_log', structured=True)`, and relevant 7-day trends via \
`ha_get_history(source='statistics', ...)`, and review the recent Tier-1 watch journal below.\n\
Only call strictly read-only ha-mcp tools (ha_get_*, ha_list_*, ha_search, ha_eval_template, ha_config_get_*, ha_config_list_*, ha_read_file); never call ha_manage_* (e.g. ha_manage_backup, ha_manage_updates) or any mutating tool, as they are permission-denied and abort this run.\n\
Look for slow-burn anomalies, repeating integration errors, sensor drift/flatlines, \
unusual energy creep, or automation gaps that haven't been automated yet.\n\
In user-facing title, summary, and message text, refer to power circuits and devices by their human-recognizable alias or load name from home-baseline.md / the entity registry (e.g., 'Kitchen GFCI / Peninsula circuit' instead of bare 'CT Clamp 3').\n\
Set `summary` to a concise plain-text preview (<=280 chars, no Markdown like `**` or backticks; empty when alert=false), and put the full Markdown audit report in `message` (posted to the rolling `HA Deep Audit` follow-up conversation).\n\
Set alert=true (severity='info' for digest/recommendations, 'warning' for real issues needing attention) \
only if there is something actionable to surface. Include `proposed_actions` (max 2, safe-direction \
services only: {safe_services}) only if immediately helpful, else [].\n\n\
## Active Monitor Alerts\n{}",
            format_str_list(active_alerts, "none"),
        );
        let journal_section = format!("\n\n## Recent Watch Journal\n{excerpt}\n");
        let live_budget = MAX_ARGV_PROMPT_BYTES
            .saturating_sub(header.len().saturating_add(journal_section.len()));
        let live_section = if raw_live_section.is_empty() {
            String::new()
        } else {
            clamp_section_bytes(&raw_live_section, live_budget)
        };
        let prompt = format!("{header}{live_section}{journal_section}");
        self.invoke(&prompt, &self.audit_model, Some(self.audit_timeout))
            .await
    }

    /// Post a deduplicated, safety-checked baseline curation proposal into an `agy` conversation.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    pub async fn run_baseline_review(
        &self,
        baseline_text: &str,
        suggested_notes: &[String],
        conversation_id: Option<&str>,
        model: &str,
    ) -> Result<(String, String), Tier2Error> {
        let baseline = if baseline_text.is_empty() {
            "(empty)"
        } else {
            baseline_text
        };
        let baseline_path = self.workspace_dir.join("home-baseline.md");
        let header = format!(
            "Review these newly staged Tier-2 Home Assistant baseline suggestions against the current \
`home-baseline.md` below. Do NOT edit any files or call any tools during this automated pass.\n\
Your job:\n\
1. Deduplicate overlapping suggestions and drop any already covered by `home-baseline.md`.\n\
2. Flag any suggestion that looks overly broad or suppresses safety/security domains \
(`lock`, `cover`, `alarm_control_panel`, `moisture`, `smoke`, `gas`).\n\
3. Present a concise numbered list of clean candidate rules ready to merge into \
`{}`, and tell the user they can reply with which numbers to approve/merge \
(e.g., `approve 1, 2; drop 3`) or `approve all`.\n\n\
## Current home-baseline.md\n",
            baseline_path.display(),
        );
        let notes_section = format!(
            "\n\n## Staged suggested-baseline-notes.md\n{}\n",
            suggested_notes.join("\n"),
        );
        let required_len = header.len().saturating_add(notes_section.len());
        if required_len > MAX_ARGV_PROMPT_BYTES {
            return Err(Tier2Error::AgyFailed(format!(
                "Staged baseline notes ({required_len} bytes with header) exceed OS argv limit ({MAX_ARGV_PROMPT_BYTES} bytes)"
            )));
        }
        let baseline_budget = MAX_ARGV_PROMPT_BYTES - required_len;
        let clamped_baseline = clamp_section_bytes(baseline, baseline_budget);
        if clamped_baseline.len() < baseline.len() {
            warn!(
                original_bytes = baseline.len(),
                truncated_bytes = clamped_baseline.len(),
                "Truncated home-baseline.md section to preserve staged notes in baseline review prompt"
            );
        }
        let prompt = format!("{header}{clamped_baseline}{notes_section}");
        self.run_rolling_conversation(
            &self.workspace_dir,
            &prompt,
            conversation_id,
            model,
            "baseline review",
        )
        .await
    }

    /// Post an actionable deep audit report into the rolling write-capable follow-up conversation.
    ///
    /// Runs in `followup_workspace_dir` (e.g. `/var/lib/antigravity/home/workspace`) while passing
    /// session-only `--settings` (`monitor-settings.json`, never saved) so the automated handoff
    /// turn cannot mutate anything, whereas subsequent interactive replies have full workspace and
    /// `ha-mcp` access.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    pub async fn post_audit_followup(
        &self,
        verdict: &Tier2Verdict,
        conversation_id: Option<&str>,
        model: &str,
    ) -> Result<(String, String), Tier2Error> {
        let baseline_path = self.workspace_dir.join("home-baseline.md");
        let stamp = format_local_time(Utc::now(), "%Y-%m-%d %H:%M");
        let prompt = format!(
            "Automated Home Assistant deep audit handoff ({stamp}) into the rolling `HA Deep Audit` \
follow-up thread. Do NOT call any tools or edit any files during this automated pass.\n\
When the user replies interactively, this conversation runs in `{}` with full `ha-mcp` and \
repository access (and the watchdog baseline file lives at `{}`).\n\
Present a concise numbered summary of the actionable findings below (noting anything resolved or \
still open if relevant from earlier turns in this thread) and invite the user to reply with which \
items to investigate, fix, add to `home-baseline.md`, or ignore.\n\n\
## Audit Verdict\n\
- Severity: {}\n\
- Fingerprint: `{}`\n\
- Title: {}\n\n\
## Full Report\n\
{}\n\n\
## Evidence\n\
{}\n",
            self.followup_workspace_dir.display(),
            baseline_path.display(),
            verdict.severity,
            verdict.fingerprint,
            verdict.title,
            verdict.message,
            format_bullets(&verdict.evidence),
        );
        self.run_rolling_conversation(
            &self.followup_workspace_dir,
            &prompt,
            conversation_id,
            model,
            "audit follow-up",
        )
        .await
    }

    async fn run_rolling_conversation(
        &self,
        cwd: &Path,
        prompt: &str,
        conversation_id: Option<&str>,
        model: &str,
        label: &str,
    ) -> Result<(String, String), Tier2Error> {
        let safe_prompt = clamp_prompt_with_warn(prompt);
        let valid_resume_id = conversation_id.filter(|id| {
            let valid = is_valid_conversation_id(id);
            if !valid {
                warn!(
                    conversation_id = id,
                    label, "Ignoring invalid rolling conversation_id; starting fresh"
                );
            }
            valid
        });

        let mut cmd = self.build_agy_cmd(&safe_prompt, model, self.timeout);
        if let Some(id) = valid_resume_id {
            cmd.extend(["--resume".to_owned(), id.to_owned()]);
        }
        let exec_timeout = self.timeout + Duration::from_secs(30);
        let mut result = self.runner.run(&cmd, cwd, exec_timeout).await?;
        if result.returncode != 0
            && valid_resume_id.is_some()
            && is_missing_conversation_error(&result)
        {
            warn!(
                conversation_id = valid_resume_id.unwrap_or_default(),
                label, "Rolling conversation missing or stale; retrying without --resume"
            );
            let fresh_cmd = self.build_agy_cmd(&safe_prompt, model, self.timeout);
            result = self.runner.run(&fresh_cmd, cwd, exec_timeout).await?;
        }
        if result.returncode != 0 {
            return Err(Tier2Error::AgyFailed(format!(
                "agy {label} failed (rc={}): {}",
                result.returncode,
                cmd_failure_detail(&result, 400)
            )));
        }
        let envelope = parse_agy_envelope(&result.stdout, &format!("agy {label} failed: "))?;
        let returned_id = opt_trimmed(envelope.conversation_id.as_ref());
        let final_id = if returned_id.is_empty() {
            valid_resume_id.unwrap_or_default().to_owned()
        } else {
            returned_id
        };
        Ok((final_id, opt_trimmed(envelope.response.as_ref())))
    }
}

impl<R: CommandRunner> Tier2Runner for Tier2Investigator<R> {
    async fn investigate_escalation(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        tier1_verdict: &Tier1Verdict,
        recent_episodes: &[String],
    ) -> Result<Tier2Verdict, Tier2Error> {
        Self::investigate_escalation(
            self,
            events,
            context_summary,
            tier1_verdict,
            recent_episodes,
        )
        .await
    }

    async fn run_deep_audit(
        &self,
        journal_excerpt: &str,
        active_alerts: &[String],
        live_context: Option<&LiveAuditContext>,
    ) -> Result<Tier2Verdict, Tier2Error> {
        Self::run_deep_audit(self, journal_excerpt, active_alerts, live_context).await
    }

    async fn run_baseline_review(
        &self,
        baseline_text: &str,
        suggested_notes: &[String],
        conversation_id: Option<&str>,
        model: &str,
    ) -> Result<(String, String), Tier2Error> {
        Self::run_baseline_review(self, baseline_text, suggested_notes, conversation_id, model)
            .await
    }

    async fn post_audit_followup(
        &self,
        verdict: &Tier2Verdict,
        conversation_id: Option<&str>,
        model: &str,
    ) -> Result<(String, String), Tier2Error> {
        Self::post_audit_followup(self, verdict, conversation_id, model).await
    }
}
