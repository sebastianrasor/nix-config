//! Pure formatting, parsing, validation, and sanitization helpers.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::models::{
    CheckOutput, DeployLog, DeployMeta, HostBuild, StatusUpdate, deserialize_opt_u64, parse_digits,
};

pub const DEFAULT_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_REPO: &str = "sebastianrasor/nix-config";
pub const DEFAULT_GITHUB_APP_DIR: &str = "/var/lib/hydra/github-app";
pub const DEFAULT_QUEUED_TIMEOUT_SECONDS: u64 = 900;
pub const TIMEOUT_CHECK_INTERVAL_SECONDS: u64 = 30;
pub const MAX_CHECK_OUTPUT_TEXT_CHARS: usize = 60_000;
pub const MAX_DIFF_SECTION_CHARS: usize = 58_000;

/// Return the current UTC Unix timestamp in seconds.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn current_epoch_secs() -> f64 {
    Utc::now().timestamp() as f64
}

/// Return `value` when present and non-empty.
#[must_use]
pub fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

fn is_safe_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Return whether `key` is a valid `deploy_meta` host key (`host_<safe>`).
#[must_use]
pub fn is_host_meta_key(key: &str) -> bool {
    key.strip_prefix("host_").is_some_and(is_safe_token)
}

/// Return whether `host` is safe to embed in URL paths and NATS keys.
#[must_use]
pub fn is_safe_host(host: &str) -> bool {
    is_safe_token(host) && !matches!(host, "." | "..")
}

/// Return whether `dep` consists solely of one or more ASCII digits.
#[must_use]
pub fn is_safe_dep_id(dep: &str) -> bool {
    !dep.is_empty() && dep.bytes().all(|b| b.is_ascii_digit())
}

/// Return whether `value` is a 40-character hexadecimal Git commit SHA.
#[must_use]
pub fn is_sha40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extract the first 40-character lowercase hex Git revision from a flake URI.
#[must_use]
pub fn extract_flake_rev(flake: &str) -> Option<&str> {
    flake
        .as_bytes()
        .windows(40)
        .find(|w| {
            w.iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        })
        .and_then(|w| std::str::from_utf8(w).ok())
}

/// Remove ANSI escape sequences from command output.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
    strip_ansi_escapes::strip_str(text)
}

/// Wrap `content` in a Markdown fenced code block safe against embedded backticks.
#[must_use]
pub fn markdown_code_block(content: &str, lang: &str) -> String {
    let longest = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    format!("{fence}{lang}\n{content}\n{fence}")
}

/// Return `url` only when it parses as a valid `http` or `https` URL.
#[must_use]
pub fn safe_http_url(url: Option<&str>) -> Option<&str> {
    url.filter(|u| Url::parse(u).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https")))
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
    non_empty(runlog_uuid).map_or_else(
        || format!("{base}/build/{req_build_id}#tabs-runcommandlogs"),
        |uuid| format!("{base}/build/{req_build_id}/runcommandlog/{uuid}"),
    )
}

/// Format an elapsed duration concisely (e.g. `17s`, `2m 5s`).
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn format_duration(seconds: Option<f64>) -> String {
    let Some(secs) = seconds else {
        return String::new();
    };
    let total = secs.round_ties_even().max(0.0) as u64;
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

/// Compute elapsed duration in seconds from a deploy log when both bounds are valid.
#[must_use]
pub fn log_duration_seconds(log_data: Option<&DeployLog>) -> Option<i64> {
    let data = log_data?;
    let (started, finished) = (data.started_at?, data.finished_at?);
    (finished >= started).then_some(finished - started)
}

/// Format a Unix epoch timestamp as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn utc_now_iso(now_secs: i64) -> String {
    DateTime::<Utc>::from_timestamp(now_secs, 0)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .format("%Y-%m-%dT%H:%M:%SZ")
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

/// Extract successful `nixosConfigurations.<host>` builds sorted with `carbon` last.
#[must_use]
pub fn extract_host_builds(builds_json: &Value) -> Vec<HostBuild> {
    let Some(items) = builds_json.as_array() else {
        return Vec::new();
    };
    let mut result: Vec<HostBuild> = items
        .iter()
        .filter_map(|raw| {
            let item: HydraBuildItem = serde_json::from_value(raw.clone()).ok()?;
            if item.buildstatus != Some(0) {
                return None;
            }
            let host = item.job?.strip_prefix("nixosConfigurations.")?.to_owned();
            let store_path = item.buildoutputs?.out?.path?;
            if !store_path.starts_with("/nix/store/") {
                return None;
            }
            Some(HostBuild {
                host,
                build_id: item.id?,
                store_path,
            })
        })
        .collect();
    result.sort_by(|a, b| (a.host == "carbon", &a.host).cmp(&(b.host == "carbon", &b.host)));
    result
}

/// Parse `configs/<host>` value `<store_path> [deployment_id [build_id]]`.
#[must_use]
pub fn parse_config_value(raw: Option<&str>) -> (Option<String>, Option<u64>) {
    let Some(mut parts) = raw.map(str::split_whitespace) else {
        return (None, None);
    };
    let Some(store_path) = parts.next() else {
        return (None, None);
    };
    (
        Some(store_path.to_owned()),
        parts.next().and_then(parse_digits),
    )
}

/// Parse `status/<host>` value `<state> <store_path> [deployment_id [build_id]]`.
#[must_use]
pub fn parse_status_line(line: &str) -> Option<StatusUpdate> {
    let mut parts = line.split_whitespace();
    let state = parts.next()?;
    let store_path = parts.next()?;
    let deployment_id = parse_digits(parts.next()?);
    let build_id = parts.next().and_then(parse_digits);
    Some(StatusUpdate {
        state: state.to_owned(),
        store_path: store_path.to_owned(),
        deployment_id,
        build_id,
    })
}

/// Build a concise, <=140-character description for a GitHub deployment status.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn format_status_description(
    gh_state: &str,
    phase: Option<&str>,
    host: Option<&str>,
    store_path: &str,
    duration_seconds: Option<i64>,
) -> String {
    let short_hash = short_store_hash(store_path);
    let target = non_empty(host).map_or_else(String::new, |h| format!(" on {h}"));
    let dur = format_duration(duration_seconds.map(|s| s as f64));

    let text = match (gh_state, phase) {
        ("in_progress", Some("waiting_for_peers")) => {
            "Waiting for peers to finish deploying".to_owned()
        }
        ("in_progress", Some("realising")) => format!("Realising closure{target}"),
        ("in_progress", Some("switching")) => format!("Running nixos-rebuild switch{target}"),
        ("in_progress", _) => format!("Deploying {short_hash}{target}"),
        ("success", Some("succeeded")) if !dur.is_empty() => {
            format!("Activated {short_hash}{target} ({dur})")
        }
        ("success", Some("succeeded")) => format!("Activated {short_hash}{target}"),
        ("success", _) => format!("Active: {short_hash}{target}"),
        ("failure", Some("failed_realise")) => format!("Failed to realise closure{target}"),
        ("failure", Some("failed_switch")) => format!("nixos-rebuild switch failed{target}"),
        ("failure", _) => format!("Deployment failed{target}"),
        _ => format!("{gh_state}: {short_hash}{target}"),
    };
    truncate_description(&text, 140)
}

fn format_links_markdown(meta: &DeployMeta, switch_log_url: Option<&str>) -> Vec<String> {
    [
        ("Hydra Build", meta.non_empty_environment_url()),
        ("Hydra RunCommand Log", meta.non_empty_log_url()),
        ("Deploy Switch Log (Tailscale)", non_empty(switch_log_url)),
    ]
    .into_iter()
    .filter_map(|(label, url)| url.map(|u| format!("[{label}]({u})")))
    .collect()
}

/// Format the initial queued GitHub Check Run output.
#[must_use]
pub fn format_queued_check_output(meta: &DeployMeta) -> CheckOutput {
    let host = meta.host.as_deref().unwrap_or("");
    let store_path = meta.store_path.as_deref().unwrap_or("");
    let short_hash = short_store_hash(store_path);
    let links = format_links_markdown(meta, None);
    let mut summary_lines = vec![
        format!("- **Host:** `{host}`"),
        "- **Status:** Queued".to_owned(),
        format!("- **Store path:** `{store_path}`"),
    ];
    if !links.is_empty() {
        summary_lines.push(format!("- **Links:** {}", links.join(" · ")));
    }
    CheckOutput {
        title: truncate_description(&format!("Queued for {host} ({short_hash})"), 255),
        summary: summary_lines.join("\n"),
        text: None,
    }
}

/// Format Markdown Check Run output with closure diff (never raw switch logs).
#[must_use]
pub fn format_check_output(
    meta: &DeployMeta,
    gh_state: &str,
    log_data: Option<&DeployLog>,
    resumed_from_timeout: bool,
    switch_log_url: Option<&str>,
) -> CheckOutput {
    let host = meta.host.as_deref().unwrap_or("");
    let store_path = non_empty(log_data.and_then(|d| d.store_path.as_deref()))
        .or(meta.store_path.as_deref())
        .unwrap_or("");
    let prev_path = log_data
        .and_then(|d| d.previous_path.as_deref())
        .unwrap_or("");
    let phase = log_data.and_then(|d| d.phase.as_deref());
    let duration = log_duration_seconds(log_data);
    let title = format_status_description(
        gh_state,
        phase,
        (!host.is_empty()).then_some(host),
        store_path,
        duration,
    );
    let status_label = match gh_state {
        "in_progress" => "In progress",
        "success" => "Succeeded",
        "failure" => "Failed",
        other => other,
    };

    let mut summary_lines = vec![
        format!("- **Host:** `{host}`"),
        format!("- **Status:** {status_label}"),
    ];
    if let Some(p) = non_empty(phase) {
        summary_lines.push(format!("- **Phase:** `{p}`"));
    }
    if let Some(secs) = duration {
        #[allow(clippy::cast_precision_loss)]
        summary_lines.push(format!(
            "- **Duration:** {}",
            format_duration(Some(secs as f64))
        ));
    }
    if !store_path.is_empty() {
        summary_lines.push(format!("- **Store path:** `{store_path}`"));
    }
    if !prev_path.is_empty() {
        summary_lines.push(format!("- **Previous path:** `{prev_path}`"));
    }
    let links = format_links_markdown(meta, switch_log_url);
    if !links.is_empty() {
        summary_lines.push(format!("- **Links:** {}", links.join(" · ")));
    }
    if resumed_from_timeout {
        summary_lines
            .push("\n> Resumed and reported status after an earlier offline timeout.".to_owned());
    }

    let note = non_empty(switch_log_url).map_or_else(String::new, |url| {
        format!(
            "\n\n_Full deploy switch logs are available privately on Tailscale: [Deploy Switch Log]({url})._"
        )
    });
    let stripped_diff = log_data.and_then(|d| d.diff.as_deref()).map(strip_ansi);
    let render_diff = |limit: usize, empty_label: &str| {
        stripped_diff.as_deref().map_or_else(
            || "_Unavailable._".to_owned(),
            |diff| {
                let trimmed = tail_chars(diff.trim(), limit);
                if trimmed.is_empty() {
                    empty_label.to_owned()
                } else {
                    markdown_code_block(&trimmed, "text")
                }
            },
        )
    };

    let mut text = format!(
        "### Closure diff\n\n{}{note}",
        render_diff(MAX_DIFF_SECTION_CHARS, "_No package changes._")
    );
    if text.chars().count() > MAX_CHECK_OUTPUT_TEXT_CHARS && stripped_diff.is_some() {
        let overhead = format!("### Closure diff\n\n{note}\n\n````text\n\n````")
            .chars()
            .count();
        let allowed = MAX_CHECK_OUTPUT_TEXT_CHARS.saturating_sub(overhead);
        text = format!(
            "### Closure diff\n\n{}{note}",
            render_diff(allowed, "_Truncated._")
        );
        if text.chars().count() > MAX_CHECK_OUTPUT_TEXT_CHARS {
            text = tail_chars(&text, MAX_CHECK_OUTPUT_TEXT_CHARS);
        }
    }

    CheckOutput {
        title,
        summary: summary_lines.join("\n"),
        text: Some(text),
    }
}

#[derive(Serialize)]
struct LogFingerprint<'a> {
    diff_len: usize,
    finished_at: Option<i64>,
    log_len: usize,
    phase: Option<&'a str>,
    started_at: Option<i64>,
}

/// Compute a short SHA-256 fingerprint of a deploy log for in-memory deduplication.
#[must_use]
pub fn log_fingerprint(log_data: Option<&DeployLog>) -> String {
    let Some(data) = log_data else {
        return String::new();
    };
    let payload = LogFingerprint {
        diff_len: data.diff.as_deref().map_or(0, |s| s.chars().count()),
        finished_at: data.finished_at,
        log_len: data.log.as_deref().map_or(0, |s| s.chars().count()),
        phase: data.phase.as_deref(),
        started_at: data.started_at,
    };
    let serialized = serde_json::to_string(&payload).unwrap_or_default();
    let digest = Sha256::digest(serialized.as_bytes());
    hex::encode(&digest[..6])
}
