//! Tier-2 deep investigator invoking read-only headless Antigravity CLI (`agy -p`).

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tracing::warn;

use crate::config::MonitorConfig;
use crate::filter::SemanticEvent;
use crate::ops::LiveAuditContext;
use crate::state::{is_truthy, py_value_to_str};
use crate::tier1::{Tier1Verdict, extract_json_object, format_episode};
use crate::{
    Severity, format_bullets, format_str_list, truncate_chars, truncate_utf8_bytes, write_atomic,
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

pub const VALID_SEVERITIES: &[&str] = &["none", "info", "warning", "critical"];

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
    #[error("Subprocess timed out after {0:.0}s")]
    Timeout(f64),
}

/// Safe remediation action proposed by Tier-2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    pub message: String,
    pub evidence: Vec<String>,
    pub suggested_baseline_note: String,
    pub proposed_actions: Vec<ProposedAction>,
    pub raw_status: String,
    pub conversation_id: String,
}

/// Captured subprocess output for injectable command runners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable command execution function matching Python's `run_fn`.
pub type CommandRunFn =
    Arc<dyn Fn(&[String], &Path, Duration) -> Result<CommandOutput, Tier2Error> + Send + Sync>;

/// Trait abstracting Tier-2 invocations so daemon logic can be tested with async stubs.
pub trait Tier2Runner: Send + Sync {
    /// Investigate a Tier-1 escalation.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    fn investigate_escalation(
        &self,
        events: &[SemanticEvent],
        context_summary: &str,
        tier1_verdict: &Tier1Verdict,
        recent_episodes: &[String],
    ) -> impl Future<Output = Result<Tier2Verdict, Tier2Error>> + Send;

    /// Run a scheduled deep audit.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    fn run_deep_audit(
        &self,
        journal_excerpt: &str,
        active_alerts: &[String],
        live_context: Option<&LiveAuditContext>,
    ) -> impl Future<Output = Result<Tier2Verdict, Tier2Error>> + Send;

    /// Curate staged baseline notes in a dedicated Antigravity conversation.
    ///
    /// # Errors
    ///
    /// Returns [`Tier2Error`] on subprocess, timeout, or output parsing failure.
    fn run_baseline_review(
        &self,
        baseline_text: &str,
        suggested_notes: &[String],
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

fn field_trimmed(map: &Map<String, Value>, key: &str, default: &str) -> String {
    let raw = map
        .get(key)
        .map_or_else(|| default.to_owned(), py_value_to_str);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        default.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn opt_trimmed(value: Option<&Value>) -> String {
    value
        .map_or_else(String::new, py_value_to_str)
        .trim()
        .to_owned()
}

fn parse_agy_envelope(raw_stdout: &str, prefix: &str) -> Result<AgyEnvelope, Tier2Error> {
    let envelope: AgyEnvelope = serde_json::from_str(raw_stdout)?;
    let status = envelope
        .status
        .as_ref()
        .map_or_else(String::new, py_value_to_str);
    if status != "SUCCESS" {
        let err = envelope.error.as_ref().map_or_else(
            || format!("agy exited with status='{status}'"),
            py_value_to_str,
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
    global_mcp_path: &Path,
    workspace_mcp_path: &Path,
) -> Result<bool, Tier2Error> {
    if !global_mcp_path.is_file() {
        return Ok(false);
    }
    let raw: Value = serde_json::from_str(&fs::read_to_string(global_mcp_path)?)?;
    let Some(source) = raw
        .get("mcpServers")
        .and_then(Value::as_object)
        .and_then(|servers| servers.get("ha-mcp"))
        .and_then(Value::as_object)
    else {
        return Ok(false);
    };

    let mut filtered: Map<String, Value> =
        ["serverUrl", "url", "headers", "oauth", "timeoutSeconds"]
            .into_iter()
            .filter_map(|key| source.get(key).map(|val| (key.to_owned(), val.clone())))
            .collect();
    filtered.insert(
        "enabledTools".to_owned(),
        Value::Array(
            READONLY_MCP_TOOLS
                .iter()
                .map(|tool| Value::String((*tool).to_owned()))
                .collect(),
        ),
    );
    let eager_tools: Map<String, Value> = EAGER_MCP_TOOLS
        .iter()
        .map(|name| ((*name).to_owned(), json!({"eager": true})))
        .collect();
    filtered.insert("tools".to_owned(), Value::Object(eager_tools));

    let payload = json!({"mcpServers": {"ha-mcp": Value::Object(filtered)}});
    let serialized = format!("{}\n", serde_json::to_string_pretty(&payload)?);
    write_atomic(workspace_mcp_path, serialized.as_bytes(), Some(0o600))?;
    Ok(true)
}

fn extract_proposed_actions(data_map: &Map<String, Value>) -> Vec<ProposedAction> {
    data_map
        .get("proposed_actions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|obj| {
            let title = field_trimmed(obj, "title", "");
            let service = field_trimmed(obj, "service", "");
            let entity_id = field_trimmed(obj, "entity_id", "");
            (!title.is_empty() && !service.is_empty() && !entity_id.is_empty()).then_some(
                ProposedAction {
                    title,
                    service,
                    entity_id,
                },
            )
        })
        .collect()
}

/// Parse the JSON envelope printed by `agy -p --output-format json`.
///
/// # Errors
///
/// Returns [`Tier2Error`] if JSON is invalid, `status != "SUCCESS"`, or no structured verdict object
/// can be extracted.
pub fn parse_agy_output(raw_stdout: &str) -> Result<Tier2Verdict, Tier2Error> {
    let envelope = parse_agy_envelope(raw_stdout, "")?;
    let data_map = envelope
        .structured_output
        .or_else(|| extract_json_object(&opt_trimmed(envelope.response.as_ref())))
        .ok_or(Tier2Error::MissingStructuredJson)?;

    let alert = data_map.get("alert").is_some_and(is_truthy);
    let severity = Severity::parse_lossy(&field_trimmed(&data_map, "severity", "none"), alert);

    Ok(Tier2Verdict {
        alert,
        severity,
        fingerprint: field_trimmed(&data_map, "fingerprint", "unknown_anomaly"),
        title: field_trimmed(&data_map, "title", "Home Assistant Anomaly"),
        message: field_trimmed(&data_map, "message", ""),
        evidence: data_map
            .get("evidence")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(py_value_to_str).collect())
            .unwrap_or_default(),
        suggested_baseline_note: field_trimmed(&data_map, "suggested_baseline_note", ""),
        proposed_actions: extract_proposed_actions(&data_map),
        raw_status: "SUCCESS".to_owned(),
        conversation_id: opt_trimmed(envelope.conversation_id.as_ref()),
    })
}

/// Copy a benign Tier-2 transcript to disk, prune old copies, and remove it from `agy`'s sidebar.
pub async fn archive_and_clean_conversation(
    agy_bin: &str,
    conversation_id: &str,
    fingerprint: &str,
    transcripts_dir: &Path,
    brain_dir: Option<&Path>,
    max_files: usize,
    run_fn: Option<&CommandRunFn>,
) -> Option<PathBuf> {
    if conversation_id.is_empty() {
        return None;
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    let base_brain = brain_dir.map_or_else(
        || home.join(".gemini/antigravity-cli/brain"),
        Path::to_path_buf,
    );
    let src = base_brain
        .join(conversation_id)
        .join(".system_generated/logs/transcript.jsonl");

    let mut saved_path: Option<PathBuf> = None;
    if src.is_file() {
        if let Err(err) = fs::create_dir_all(transcripts_dir) {
            warn!(
                "Failed to create transcripts dir {}: {err}",
                transcripts_dir.display()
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
            match fs::copy(&src, &dest) {
                Ok(_) => {
                    saved_path = Some(dest);
                    prune_transcripts(transcripts_dir, max_files);
                }
                Err(err) => warn!(
                    "Failed to archive transcript {} to {}: {err}",
                    src.display(),
                    dest.display()
                ),
            }
        }
    }

    let cwd = if transcripts_dir.is_dir() {
        transcripts_dir.to_path_buf()
    } else {
        home
    };
    let args: Vec<String> = [agy_bin, "conversations", "clean", "--yes", conversation_id]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let clean_timeout = Duration::from_secs(30);
    let result = match run_fn {
        Some(runner) => runner(&args, &cwd, clean_timeout),
        None => default_run_subprocess(&args, &cwd, clean_timeout).await,
    };
    match result {
        Ok(res) if res.returncode != 0 => warn!(
            "Failed to clean benign conversation {conversation_id} (rc={}): {}",
            res.returncode,
            cmd_failure_detail(&res, 200)
        ),
        Err(err) => warn!("Failed to clean benign conversation {conversation_id}: {err}"),
        Ok(_) => {}
    }
    saved_path
}

fn prune_transcripts(transcripts_dir: &Path, max_files: usize) {
    if max_files == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(transcripts_dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, String, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl") && path.is_file())
        .map(|path| {
            let mtime = fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let name = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            (mtime, name, path)
        })
        .collect();
    if files.len() <= max_files {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, stale) in &files[..files.len() - max_files] {
        let _ = fs::remove_file(stale);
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

fn clamp_prompt_with_warn(prompt: &str) -> String {
    let safe = clamp_prompt_bytes(prompt, MAX_ARGV_PROMPT_BYTES);
    if safe != prompt {
        warn!(
            "Truncated Tier-2 prompt from {} to {} UTF-8 bytes for argv safety",
            prompt.len(),
            safe.len()
        );
    }
    safe
}

/// Execute a subprocess asynchronously with captured UTF-8 stdout/stderr, `kill_on_drop(true)`,
/// and a wall-clock timeout.
///
/// # Errors
///
/// Returns [`Tier2Error::Io`] if spawning fails or [`Tier2Error::Timeout`] if the child exceeds
/// `timeout`.
pub async fn default_run_subprocess(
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let effective_timeout = timeout.max(Duration::from_millis(1));

    let read_stdout = async {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            pipe.read_to_end(&mut buf).await?;
        }
        Ok::<Vec<u8>, std::io::Error>(buf)
    };
    let read_stderr = async {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            pipe.read_to_end(&mut buf).await?;
        }
        Ok::<Vec<u8>, std::io::Error>(buf)
    };

    let run_fut = async {
        let (status, stdout_bytes, stderr_bytes) =
            tokio::try_join!(child.wait(), read_stdout, read_stderr)?;
        Ok::<_, std::io::Error>((status, stdout_bytes, stderr_bytes))
    };

    let Ok(res) = tokio::time::timeout(effective_timeout, run_fut).await else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(Tier2Error::Timeout(timeout.as_secs_f64()));
    };
    let (status, stdout_bytes, stderr_bytes) = res?;
    Ok(CommandOutput {
        returncode: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

/// Runs isolated, read-only headless `agy -p` investigations.
pub struct Tier2Investigator {
    pub agy_bin: String,
    pub workspace_dir: PathBuf,
    pub settings_file: PathBuf,
    pub schema_file: PathBuf,
    pub tier2_model: String,
    pub audit_model: String,
    pub timeout: Duration,
    pub audit_timeout: Duration,
    run_fn: Option<CommandRunFn>,
}

impl std::fmt::Debug for Tier2Investigator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tier2Investigator")
            .field("agy_bin", &self.agy_bin)
            .field("workspace_dir", &self.workspace_dir)
            .field("tier2_model", &self.tier2_model)
            .field("audit_model", &self.audit_model)
            .finish_non_exhaustive()
    }
}

impl Tier2Investigator {
    #[must_use]
    pub fn new(
        agy_bin: impl Into<String>,
        workspace_dir: impl Into<PathBuf>,
        settings_file: impl Into<PathBuf>,
        schema_file: impl Into<PathBuf>,
    ) -> Self {
        Self {
            agy_bin: agy_bin.into(),
            workspace_dir: workspace_dir.into(),
            settings_file: settings_file.into(),
            schema_file: schema_file.into(),
            tier2_model: "gemini-4-neon-medium".to_owned(),
            audit_model: "gemini-4-neon-high".to_owned(),
            timeout: Duration::from_secs(180),
            audit_timeout: Duration::from_secs(600),
            run_fn: None,
        }
    }

    #[must_use]
    pub fn from_config(config: &MonitorConfig) -> Self {
        Self::new(
            &config.agy_bin,
            config.workspace_dir(),
            config.monitor_settings_file(),
            config.verdict_schema_file(),
        )
        .with_models(&config.tier2_model, &config.audit_model)
        .with_timeouts(config.tier2_timeout, config.audit_timeout)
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
    pub fn with_run_fn(mut self, run_fn: CommandRunFn) -> Self {
        self.run_fn = Some(run_fn);
        self
    }

    async fn exec(&self, cmd: &[String], timeout: Duration) -> Result<CommandOutput, Tier2Error> {
        match self.run_fn.as_ref() {
            Some(runner) => runner(cmd, &self.workspace_dir, timeout),
            None => default_run_subprocess(cmd, &self.workspace_dir, timeout).await,
        }
    }

    fn build_agy_cmd(&self, prompt: &str, model: &str, timeout: Duration) -> Vec<String> {
        vec![
            self.agy_bin.clone(),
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
        ]
    }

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
            .exec(&cmd, effective_timeout + Duration::from_secs(30))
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
        let prompt = format!(
            "Investigate this Tier-1 Home Assistant escalation and determine whether it is a \
real anomaly worth alerting the homeowner about.\n\
First read `home-baseline.md` if needed, then verify using read-only ha-mcp tools \
(ha_get_history, ha_get_logs, ha_get_automation_traces, ha_config_get_automation, ha_eval_template, ha_get_state, \
ha_get_entity, ha_get_device). \
Only call strictly read-only ha-mcp tools (ha_get_*, ha_list_*, ha_search, ha_eval_template, ha_config_get_*, ha_config_list_*, ha_read_file); never call ha_manage_* or mutating tools (they are permission-denied and abort the run). \
If this turns out to be benign or expected, set alert=false, severity='none', \
proposed_actions=[], and propose a concise one-line `suggested_baseline_note` so Tier 1 stops escalating it (for autonomous, thermostatic, or scheduled systems, state them as state-independent — do NOT qualify them with 'while Asleep', 'while Awake', or time of day).\n\
In user-facing title and message text, refer to power circuits and devices by their human-recognizable alias or load name from home-baseline.md / the entity registry rather than bare clamp numbers (e.g., 'Kitchen GFCI / Peninsula circuit' instead of 'CT Clamp 3').\n\
When alert=true, you may include up to 2 `proposed_actions` (short <=20 char `title`, \
`service`, and exact `entity_id`) ONLY from these safe-direction services when one-tap \
remediation directly helps: cover.close_cover, lock.lock, light.turn_off, switch.turn_off, \
fan.turn_off, media_player.turn_off, climate.turn_off, vacuum.return_to_base; otherwise use []. \
Also include a concise `suggested_baseline_note` describing the pattern in case the homeowner \
taps 'Normal (Learn)'.\n\n\
## Tier-1 Escalation\n\
- Reason: {}\n\
- Note: {}\n\
- Entities of interest: {}\n\n\
## Current Home Snapshot\n{context_summary}\n\n\
## Recent Episode Summaries\n{}\n\n\
## Episode Events\n{}\n",
            tier1_verdict.reason,
            tier1_verdict.note,
            format_str_list(&tier1_verdict.entities_of_interest, "none listed"),
            format_bullets(recent_episodes),
            format_episode(events)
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
        let excerpt = if journal_excerpt.is_empty() {
            "(empty)"
        } else {
            journal_excerpt
        };
        let live_section = live_context
            .filter(|ctx| !ctx.context_summary.is_empty())
            .map(|ctx| {
                format!(
                    "\n## Live Daemon Snapshot (ws_connected={}, entities={})\n{}\n\n\
                     ## Active Tier-2 Benign Clearances\n{}\n",
                    ctx.ws_connected,
                    ctx.entity_count,
                    ctx.context_summary,
                    format_bullets(&ctx.active_clearances),
                )
            })
            .unwrap_or_default();
        let prompt = format!(
            "Run the scheduled deep audit of the Home Assistant installation.\n\
Read `home-baseline.md`, inspect `ha_get_logs(source='system')`, \
`ha_get_logs(source='error_log', structured=True)`, and relevant 7-day trends via \
`ha_get_history(source='statistics', ...)`, and review the recent Tier-1 watch journal below.\n\
Only call strictly read-only ha-mcp tools (ha_get_*, ha_list_*, ha_search, ha_eval_template, ha_config_get_*, ha_config_list_*, ha_read_file); never call ha_manage_* (e.g. ha_manage_backup, ha_manage_updates) or any mutating tool, as they are permission-denied and abort this run.\n\
Look for slow-burn anomalies, repeating integration errors, sensor drift/flatlines, \
unusual energy creep, or automation gaps that haven't been automated yet.\n\
In user-facing title and message text, refer to power circuits and devices by their human-recognizable alias or load name from home-baseline.md / the entity registry (e.g., 'Kitchen GFCI / Peninsula circuit' instead of bare 'CT Clamp 3').\n\
Set alert=true (severity='info' for digest/recommendations, 'warning' for real issues needing attention) \
only if there is something actionable to surface. Include `proposed_actions` (max 2, safe-direction \
services only: cover.close_cover, lock.lock, light.turn_off, switch.turn_off, fan.turn_off, \
media_player.turn_off, climate.turn_off, vacuum.return_to_base) only if immediately helpful, else [].\n\n\
## Active Monitor Alerts\n{}{live_section}\n\n\
## Recent Watch Journal\n{excerpt}\n",
            format_str_list(active_alerts, "none"),
        );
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
        let prompt = format!(
            "Review these newly staged Tier-2 Home Assistant baseline suggestions against the current \
`home-baseline.md` below. Do NOT edit any files or call any tools during this automated pass.\n\
Your job:\n\
1. Deduplicate overlapping suggestions and drop any already covered by `home-baseline.md`.\n\
2. Flag any suggestion that looks overly broad or suppresses safety/security domains \
(`lock`, `cover`, `alarm_control_panel`, `moisture`, `smoke`, `gas`).\n\
3. Present a concise numbered list of clean candidate rules ready to merge into \
`/var/lib/antigravity/home/ha-monitor/workspace/home-baseline.md`, and tell the user they \
can reply with which numbers to approve/merge (e.g., `approve 1, 2; drop 3`) or `approve all`.\n\n\
## Current home-baseline.md\n{baseline}\n\n\
## Staged suggested-baseline-notes.md\n{}\n",
            suggested_notes.join("\n"),
        );
        let safe_prompt = clamp_prompt_with_warn(&prompt);

        let mut cmd = self.build_agy_cmd(&safe_prompt, model, self.timeout);
        if let Some(id) = conversation_id {
            cmd.extend(["--resume".to_owned(), id.to_owned()]);
        }
        let exec_timeout = self.timeout + Duration::from_secs(30);
        let mut result = self.exec(&cmd, exec_timeout).await?;
        if result.returncode != 0 && conversation_id.is_some() {
            let fresh_cmd = self.build_agy_cmd(&safe_prompt, model, self.timeout);
            result = self.exec(&fresh_cmd, exec_timeout).await?;
        }
        if result.returncode != 0 {
            return Err(Tier2Error::AgyFailed(format!(
                "agy baseline review failed (rc={}): {}",
                result.returncode,
                cmd_failure_detail(&result, 400)
            )));
        }
        let envelope = parse_agy_envelope(&result.stdout, "agy baseline review failed: ")?;
        let returned_id = opt_trimmed(envelope.conversation_id.as_ref());
        let final_id = if returned_id.is_empty() {
            conversation_id.unwrap_or_default().to_owned()
        } else {
            returned_id
        };
        Ok((final_id, opt_trimmed(envelope.response.as_ref())))
    }
}

impl Tier2Runner for Tier2Investigator {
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
}
