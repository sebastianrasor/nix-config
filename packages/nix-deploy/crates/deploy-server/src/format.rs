//! Pure formatting, parsing, validation, and sanitization helpers.

use std::path::Path;

pub use deploy_protocol::is_safe_store_path;
use deploy_protocol::{DeployPhase, is_safe_host};
use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

use crate::store::DeploymentRecord;

pub const DEFAULT_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_REPO: &str = "sebastianrasor/nix-config";
pub const DEFAULT_GITHUB_APP_DIR: &str = "/var/lib/hydra/github-app";
pub const DEFAULT_QUEUED_TIMEOUT_SECONDS: u64 = 900;
pub const DEFAULT_PEER_WAIT_TIMEOUT_SECONDS: u64 = 900;
pub const TIMEOUT_CHECK_INTERVAL_SECONDS: u64 = 30;
pub const MAX_CHECK_OUTPUT_TEXT_CHARS: usize = 60_000;
pub const MAX_CHECK_SUMMARY_CHARS: usize = 60_000;
pub const MAX_DIFF_SECTION_CHARS: usize = 58_000;
const MAX_SWITCH_LOG_URL_CHARS: usize = 2_048;

/// Successful `nixosConfigurations.<host>` build extracted from Hydra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBuild {
    pub host: String,
    pub build_id: u64,
    pub store_path: String,
}

/// Output payload for a GitHub Check Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckOutput {
    pub title: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Return current Unix epoch timestamp in seconds.
#[must_use]
pub fn now_epoch_secs() -> i64 {
    Timestamp::now().as_second()
}

/// Return `value` when present and non-empty.
#[must_use]
pub fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

/// Parse a non-empty ASCII-digit string into a `u64`.
#[must_use]
pub fn parse_digits(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// Parse a non-negative integer from a JSON value (int or all-digit string, never bool).
#[must_use]
pub fn parse_json_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(num) => num.as_u64(),
        Value::String(text) => parse_digits(text),
        _ => None,
    }
}

/// Serde deserializer accepting non-negative JSON ints or all-digit strings (never bool).
///
/// # Errors
/// Returns a deserialization error only when the underlying JSON stream is malformed.
pub fn deserialize_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(parse_json_u64(
        Option::<Value>::deserialize(deserializer)?.as_ref(),
    ))
}

/// Return whether `value` is a 40-character hexadecimal Git commit SHA.
#[must_use]
pub fn is_sha40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Errors returned when reading a byte-capped HTTP response body.
#[derive(Debug, Error)]
pub enum ReadBodyError {
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("HTTP response body exceeded {max_bytes} byte limit")]
    TooLarge { max_bytes: usize },
}

/// Read an HTTP response body into memory while enforcing a hard byte cap.
///
/// # Errors
/// Returns [`ReadBodyError::TooLarge`] if `Content-Length` or streamed bytes exceed `max_bytes`,
/// or [`ReadBodyError::Http`] if streaming fails.
pub async fn read_bounded_http_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadBodyError> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ReadBodyError::TooLarge { max_bytes });
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ReadBodyError::TooLarge { max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn is_repo_match(candidate: &str, expected_repo: &str) -> bool {
    let trimmed = candidate.trim_matches('/').trim_end_matches(".git");
    trimmed.eq_ignore_ascii_case(expected_repo)
}

/// Extract a lowercased 40-character hexadecimal Git revision from a flake URI.
///
/// Checks `github:<owner>/<repo>/<sha40>` and `git+...` URLs with a `rev=<sha40>` query parameter.
#[must_use]
pub fn extract_flake_rev(flake: &str) -> Option<String> {
    extract_flake_rev_inner(flake, None)
}

/// Extract a lowercased 40-character hexadecimal Git revision from a flake URI only when it
/// belongs to `expected_repo` (`owner/repo`).
#[must_use]
pub fn extract_flake_rev_for_repo(flake: &str, expected_repo: &str) -> Option<String> {
    extract_flake_rev_inner(flake, Some(expected_repo))
}

fn extract_flake_rev_inner(flake: &str, expected_repo: Option<&str>) -> Option<String> {
    let without_fragment = flake.split('#').next().unwrap_or(flake);
    if let Some(rest) = without_fragment.strip_prefix("github:") {
        let path = rest.split('?').next().unwrap_or(rest);
        let mut parts = path.split('/');
        let (Some(owner), Some(repo), Some(rev), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        if let Some(expected) = expected_repo
            && !is_repo_match(&format!("{owner}/{repo}"), expected)
        {
            return None;
        }
        return is_sha40(rev).then(|| rev.to_ascii_lowercase());
    }
    if let Some(url_part) = without_fragment.strip_prefix("git+")
        && let Ok(parsed) = Url::parse(url_part)
    {
        if let Some(expected) = expected_repo
            && !is_repo_match(parsed.path(), expected)
        {
            return None;
        }
        return parsed
            .query_pairs()
            .find(|(k, _)| k == "rev")
            .and_then(|(_, v)| is_sha40(&v).then(|| v.to_ascii_lowercase()));
    }
    None
}

/// Remove ANSI escape sequences from command output.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    strip_ansi_escapes::strip_str(text)
}

fn markdown_fence(content: &str) -> String {
    let longest = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(3.max(longest + 1))
}

/// Wrap `content` in a Markdown fenced code block safe against embedded backticks.
#[must_use]
pub fn markdown_code_block(content: &str, lang: &str) -> String {
    let fence = markdown_fence(content);
    format!("{fence}{lang}\n{content}\n{fence}")
}

/// Return a normalized `http`/`https` URL string, rejecting control chars, whitespace, `()`, and `<>`.
#[must_use]
pub fn safe_http_url(url: Option<&str>) -> Option<String> {
    let raw = url?;
    let is_bad =
        |c: char| c.is_ascii_control() || c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>');
    if raw.chars().any(is_bad) {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let normalized = parsed.to_string();
    (!normalized.chars().any(is_bad)).then_some(normalized)
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let suffix = "\n... (truncated)";
    let suffix_len = suffix.chars().count();
    let (keep, tail) = if limit > suffix_len {
        (limit - suffix_len, suffix)
    } else {
        (limit, "")
    };
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(tail);
    out
}

/// Normalize text to a single line within `limit` Unicode scalar values.
#[must_use]
pub fn truncate_description(text: &str, limit: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= limit {
        return clean;
    }
    if limit <= 3 {
        return clean.chars().take(limit).collect();
    }
    let mut out: String = clean.chars().take(limit - 3).collect();
    out.push_str("...");
    out
}

/// Keep the trailing portion of `text` when it exceeds `limit` Unicode scalar values.
#[must_use]
pub fn tail_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    let prefix = "... (truncated)\n";
    let prefix_len = prefix.chars().count();
    let (head, keep) = if limit > prefix_len {
        (prefix, limit - prefix_len)
    } else {
        ("", limit)
    };
    let start = text
        .char_indices()
        .nth(count - keep)
        .map_or(text.len(), |(i, _)| i);
    format!("{head}{}", &text[start..])
}

/// Return the first 8 characters of a Nix store path hash.
#[must_use]
pub fn short_store_hash(store_path: &str) -> String {
    let rest = store_path.strip_prefix("/nix/store/").unwrap_or(store_path);
    let token = rest
        .split('-')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(store_path);
    token.chars().take(8).collect()
}

/// Extract Hydra's `RunCommand` log UUID when `fd_path` symlinks to a hyphenated UUID file.
#[must_use]
pub fn detect_runlog_uuid(fd_path: &Path) -> Option<String> {
    let target = std::fs::read_link(fd_path).ok()?;
    let name = target.file_name()?.to_str()?;
    (name.len() == 36 && Uuid::parse_str(name).is_ok()).then(|| name.to_owned())
}

/// Build the URL for Hydra's `RunCommand` log viewer or its fallback tab.
#[must_use]
pub fn build_runlog_url(hydra_url: &str, req_build_id: u64, runlog_uuid: Option<&str>) -> String {
    let base = hydra_url.trim_end_matches('/');
    non_empty(runlog_uuid)
        .and_then(|raw| {
            (raw.len() == 36)
                .then(|| Uuid::parse_str(raw).ok())
                .flatten()
        })
        .map_or_else(
            || format!("{base}/build/{req_build_id}#tabs-runcommandlogs"),
            |uuid| {
                format!(
                    "{base}/build/{req_build_id}/runcommandlog/{}",
                    uuid.hyphenated()
                )
            },
        )
}

/// Format an elapsed integer duration concisely (e.g. `17s`, `2m 5s`).
#[must_use]
pub fn format_duration(seconds: Option<i64>) -> String {
    let Some(raw) = seconds else {
        return String::new();
    };
    let total = raw.max(0);
    if total < 60 {
        return format!("{total}s");
    }
    let minutes = total / 60;
    let rem = total % 60;
    if minutes < 60 {
        return if rem != 0 {
            format!("{minutes}m {rem}s")
        } else {
            format!("{minutes}m")
        };
    }
    let hours = minutes / 60;
    let rem_minutes = minutes % 60;
    if rem_minutes != 0 {
        format!("{hours}h {rem_minutes}m")
    } else {
        format!("{hours}h")
    }
}

/// Format a Unix epoch timestamp as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn utc_iso(epoch_secs: i64) -> String {
    Timestamp::from_second(epoch_secs)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

#[derive(Deserialize)]
struct HydraBuildItem {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    id: Option<u64>,
    buildstatus: Option<i64>,
    job: Option<String>,
    buildoutputs: Option<HydraBuildOutputs>,
}

#[derive(Deserialize)]
struct HydraBuildOutputs {
    out: Option<HydraOutputPath>,
}

#[derive(Deserialize)]
struct HydraOutputPath {
    path: Option<String>,
}

/// Extract successful `nixosConfigurations.<host>` builds sorted with `self_host` last.
#[must_use]
pub fn extract_host_builds(builds_json: &Value, self_host: Option<&str>) -> Vec<HostBuild> {
    let Some(items) = builds_json.as_array() else {
        return Vec::new();
    };
    let mut result: Vec<HostBuild> = items
        .iter()
        .filter_map(|raw| {
            let item = HydraBuildItem::deserialize(raw).ok()?;
            if item.buildstatus != Some(0) {
                return None;
            }
            let host = item.job?.strip_prefix("nixosConfigurations.")?.to_owned();
            if !is_safe_host(&host) {
                return None;
            }
            let store_path = item.buildoutputs?.out?.path?;
            if !is_safe_store_path(&store_path) {
                return None;
            }
            Some(HostBuild {
                host,
                build_id: item.id?,
                store_path,
            })
        })
        .collect();
    result.sort_by(|a, b| {
        let a_self = self_host == Some(a.host.as_str());
        let b_self = self_host == Some(b.host.as_str());
        (a_self, &a.host, std::cmp::Reverse(a.build_id)).cmp(&(
            b_self,
            &b.host,
            std::cmp::Reverse(b.build_id),
        ))
    });
    result.dedup_by(|a, b| a.host == b.host);
    result
}

/// Build a concise, <=140-character description for a GitHub deployment status.
#[must_use]
pub fn format_status_description(dep: &DeploymentRecord) -> String {
    let short_hash = short_store_hash(&dep.store_path);
    let host = &dep.host;
    let dur = format_duration(dep.duration_seconds());

    let text = match dep.phase {
        DeployPhase::Queued => format!("Queued for {host} ({short_hash})"),
        DeployPhase::WaitingForPeers => dep
            .peer_hold_reason
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(
                || "Waiting for peers to finish deploying".to_owned(),
                |reason| format!("Held for peer: {reason}"),
            ),
        DeployPhase::Realising => format!("Realising closure on {host}"),
        DeployPhase::Switching => format!("Switching configuration on {host}"),
        DeployPhase::Verifying => format!("Verifying new generation on {host}"),
        DeployPhase::Committing => format!("Committing bootloader entry on {host}"),
        DeployPhase::Succeeded if !dur.is_empty() => {
            format!("Activated {short_hash} on {host} ({dur})")
        }
        DeployPhase::Succeeded => format!("Activated {short_hash} on {host}"),
        DeployPhase::RollingBack => format!("Rolling back failed switch on {host}"),
        DeployPhase::RestoringState if dep.stale_notified => {
            format!("STALE: Restoring state on {host}")
        }
        DeployPhase::RestoringState => format!("Restoring state on {host}"),
        DeployPhase::RolledBack => format!("Rolled back failed deployment on {host}"),
        DeployPhase::RolledBackStateRestored => {
            format!("[STATE RESTORED] Rolled back {host}")
        }
        DeployPhase::RejectedByAgent => format!("Rejected previously failed closure on {host}"),
        DeployPhase::FailedRealise => format!("Failed to realise closure on {host}"),
        DeployPhase::FailedSwitch => format!("Switch failed on {host}"),
        DeployPhase::FailedRollback => dep
            .parsed_recovery_summary()
            .and_then(|s| s.failed_stage)
            .map_or_else(
                || format!("Rollback failed on {host}"),
                |stage| format!("Rollback failed on {host} ({})", stage.label()),
            ),
    };
    truncate_description(&text, 140)
}

fn format_links_markdown(dep: &DeploymentRecord, switch_log_url: Option<&str>) -> Vec<String> {
    [
        ("Hydra Build", dep.non_empty_environment_url()),
        ("Hydra RunCommand Log", dep.non_empty_log_url()),
        ("Deploy Switch Log (Tailscale)", non_empty(switch_log_url)),
    ]
    .into_iter()
    .filter_map(|(label, url)| safe_http_url(url).map(|u| format!("[{label}]({u})")))
    .collect()
}

/// Format the initial queued GitHub Check Run output.
#[must_use]
pub fn format_queued_check_output(dep: &DeploymentRecord) -> CheckOutput {
    let links = format_links_markdown(dep, None);
    let mut summary_lines = vec![
        format!("- **Host:** `{}`", dep.host),
        "- **Status:** Queued".to_owned(),
        format!("- **Store path:** `{}`", dep.store_path),
    ];
    if !links.is_empty() {
        summary_lines.push(format!("- **Links:** {}", links.join(" · ")));
    }
    CheckOutput {
        title: truncate_description(&format_status_description(dep), 255),
        summary: truncate_chars(&summary_lines.join("\n"), MAX_CHECK_SUMMARY_CHARS),
        text: None,
    }
}

/// Format a recovery summary's UTC window, or an empty string if neither timestamp is set.
#[must_use]
pub fn format_recovery_window(summary: &deploy_protocol::RecoverySummary) -> String {
    if summary.snapshot_created_at.is_none() && summary.restored_at.is_none() {
        return String::new();
    }
    let start = summary
        .snapshot_created_at
        .map_or_else(|| "unknown".to_owned(), utc_iso);
    let end = summary
        .restored_at
        .map_or_else(|| "pending".to_owned(), utc_iso);
    format!("{start} → {end}")
}

/// Format recovery trigger units cleanly for Markdown, plain text, and HTML output.
#[must_use]
pub fn format_trigger_units(summary: &deploy_protocol::RecoverySummary, backtick: bool) -> String {
    summary
        .trigger_units
        .iter()
        .map(|u| {
            let name = if backtick {
                format!("`{}`", u.unit)
            } else {
                u.unit.clone()
            };
            if u.restart_delta > 0 {
                format!("{name} (restarts +{})", u.restart_delta)
            } else {
                name
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_recovery_summary_lines(
    lines: &mut Vec<String>,
    summary: &deploy_protocol::RecoverySummary,
) {
    if let Some(stage) = summary.failed_stage {
        lines.push(format!("- **Failed stage:** `{stage}` ({})", stage.label()));
    }
    let window = format_recovery_window(summary);
    if !window.is_empty() {
        lines.push(format!("- **Recovery window (UTC):** `{window}`"));
    }
    if !summary.trigger_units.is_empty() {
        lines.push(format!(
            "- **Trigger units:** {}",
            format_trigger_units(summary, true)
        ));
    }
    for (label, value) in [
        ("Rewound scope", summary.rewound_scope.as_deref()),
        (
            "External drift note",
            summary.external_drift_note.as_deref(),
        ),
        ("Detail", summary.detail.as_deref()),
    ] {
        if let Some(text) = non_empty(value) {
            lines.push(format!("- **{label}:** {text}"));
        }
    }
    if let Some(snap) = non_empty(summary.forensic_snapshot.as_deref()) {
        lines.push(format!("- **Forensic snapshot:** `{snap}`"));
    }
}

/// Format Markdown Check Run output with closure diff (never raw switch logs).
#[must_use]
pub fn format_check_output(
    dep: &DeploymentRecord,
    resumed_from_timeout: bool,
    switch_log_url: Option<&str>,
) -> CheckOutput {
    let title = format_status_description(dep);
    let status_label = match dep.phase.github_state() {
        "in_progress" => "In progress",
        "success" => "Succeeded",
        "failure" => "Failed",
        other => other,
    };

    let mut summary_lines = Vec::new();
    let recovery = dep.parsed_recovery_summary();
    if dep.phase == DeployPhase::RolledBackStateRestored
        || recovery.as_ref().is_some_and(|r| r.state_restored)
    {
        summary_lines.push(
            "> **[STATE RESTORED]** Pre-switch mutable state snapshot was restored during recovery."
                .to_owned(),
        );
    }
    if dep.phase == DeployPhase::RestoringState && dep.stale_notified {
        summary_lines.push(
            "> **STALE:** Host has remained in `restoring_state` past the staleness threshold."
                .to_owned(),
        );
    }
    summary_lines.push(format!("- **Host:** `{}`", dep.host));
    summary_lines.push(format!("- **Status:** {status_label}"));
    summary_lines.push(format!("- **Phase:** `{}`", dep.phase));
    if let Some(secs) = dep.duration_seconds() {
        summary_lines.push(format!("- **Duration:** {}", format_duration(Some(secs))));
    }
    if !dep.store_path.is_empty() {
        summary_lines.push(format!("- **Store path:** `{}`", dep.store_path));
    }
    if let Some(prev) = non_empty(dep.previous_path.as_deref()) {
        summary_lines.push(format!("- **Previous path:** `{prev}`"));
    }
    if let Some(reason) = non_empty(dep.peer_hold_reason.as_deref()) {
        summary_lines.push(format!("- **Peer hold reason:** {reason}"));
    }
    if dep.quarantined {
        summary_lines.push("- **Quarantined:** yes".to_owned());
    }
    if let Some(summary) = recovery.as_ref() {
        push_recovery_summary_lines(&mut summary_lines, summary);
    }
    let links = format_links_markdown(dep, switch_log_url);
    if !links.is_empty() {
        summary_lines.push(format!("- **Links:** {}", links.join(" · ")));
    }
    if resumed_from_timeout {
        summary_lines
            .push("\n> Resumed and reported status after an earlier offline timeout.".to_owned());
    }

    let safe_switch_url = safe_http_url(non_empty(switch_log_url))
        .filter(|u| u.chars().count() <= MAX_SWITCH_LOG_URL_CHARS);
    let note = safe_switch_url.as_deref().map_or_else(String::new, |url| {
        format!(
            "\n\n_Full deploy switch logs are available privately on Tailscale: [Deploy Switch Log]({url})._"
        )
    });
    let stripped_diff = dep.diff.as_deref().map(strip_ansi);
    let header = "### Closure diff\n\n";
    let body = match stripped_diff.as_deref().map(str::trim) {
        None => "_Unavailable._".to_owned(),
        Some("") => "_No package changes._".to_owned(),
        Some(trimmed) => {
            let mut limit = MAX_DIFF_SECTION_CHARS.min(MAX_CHECK_OUTPUT_TEXT_CHARS);
            let mut candidate = tail_chars(trimmed, limit);
            let mut block = markdown_code_block(&candidate, "text");
            let fixed_overhead = header.chars().count() + note.chars().count();
            for _ in 0..4 {
                if fixed_overhead + block.chars().count() <= MAX_CHECK_OUTPUT_TEXT_CHARS {
                    break;
                }
                let fence_len = markdown_fence(&candidate).len();
                let overhead = fixed_overhead + fence_len * 2 + "text\n\n".len();
                let allowed = MAX_CHECK_OUTPUT_TEXT_CHARS.saturating_sub(overhead);
                if allowed == 0 || allowed >= limit {
                    "_Truncated._".clone_into(&mut block);
                    break;
                }
                limit = allowed;
                candidate = tail_chars(trimmed, limit);
                block = markdown_code_block(&candidate, "text");
            }
            if fixed_overhead + block.chars().count() > MAX_CHECK_OUTPUT_TEXT_CHARS {
                "_Truncated._".to_owned()
            } else {
                block
            }
        }
    };

    let mut text = format!("{header}{body}{note}");
    if text.chars().count() > MAX_CHECK_OUTPUT_TEXT_CHARS {
        text = truncate_chars(&text, MAX_CHECK_OUTPUT_TEXT_CHARS);
    }

    CheckOutput {
        title,
        summary: truncate_chars(&summary_lines.join("\n"), MAX_CHECK_SUMMARY_CHARS),
        text: Some(text),
    }
}

/// Compute a short SHA-256 hex digest of an optional closure diff.
///
/// Prefixes a tag byte so `None` (unavailable) and `Some("")` (no changes) never collide.
#[must_use]
pub fn diff_hash(diff: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    match diff {
        None => hasher.update(*b"N"),
        Some(text) => {
            hasher.update(*b"S");
            hasher.update(text.as_bytes());
        }
    }
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

/// Compute a short SHA-256 hex digest of an optional serialized recovery summary.
///
/// Prefixes a tag byte so `None` and `Some("")` never collide.
#[must_use]
pub fn recovery_summary_hash(summary: Option<&str>) -> String {
    diff_hash(summary)
}

#[derive(Serialize)]
struct DiffFingerprint<'a> {
    phase: &'a str,
    diff_hash: String,
    recovery_summary_hash: String,
    previous_path: Option<&'a str>,
    store_path: &'a str,
    rev: Option<&'a str>,
    log_url: Option<&'a str>,
    environment_url: Option<&'a str>,
    finished_at: Option<i64>,
    started_at: Option<i64>,
    timeout_state: &'static str,
    superseded: bool,
    quarantined: bool,
    stale_notified: bool,
    peer_hold_reason: Option<&'a str>,
}

/// Compute a short SHA-256 fingerprint of deployment metadata for GitHub dedup.
#[must_use]
pub fn deployment_fingerprint(dep: &DeploymentRecord) -> String {
    let timeout_state = match dep.timeout {
        crate::store::TimeoutState::None => "none",
        crate::store::TimeoutState::TimedOut => "timed_out",
        crate::store::TimeoutState::Resumed => "resumed",
    };
    let payload = DiffFingerprint {
        phase: dep.phase.as_str(),
        diff_hash: diff_hash(dep.diff.as_deref()),
        recovery_summary_hash: recovery_summary_hash(dep.recovery_summary.as_deref()),
        previous_path: dep.previous_path.as_deref(),
        store_path: &dep.store_path,
        rev: dep.rev.as_deref(),
        log_url: dep.log_url.as_deref(),
        environment_url: dep.environment_url.as_deref(),
        finished_at: dep.finished_at,
        started_at: dep.started_at,
        timeout_state,
        superseded: dep.superseded,
        quarantined: dep.quarantined,
        stale_notified: dep.stale_notified,
        peer_hold_reason: dep.peer_hold_reason.as_deref(),
    };
    let serialized = serde_json::to_string(&payload).unwrap_or_default();
    let digest = Sha256::digest(serialized.as_bytes());
    hex::encode(&digest[..6])
}
