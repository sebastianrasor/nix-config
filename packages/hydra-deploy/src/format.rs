//! Pure formatting, parsing, validation, and sanitization helpers.

use std::path::Path;

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::Value;
use url::Url;
use uuid::Uuid;

use crate::models::{
    ActionableState, CheckOutput, DeployLog, DeployMeta, DeployPhase, DeploymentState, HostBuild,
    StatusUpdate, deserialize_opt_u64, parse_digits,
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
pub fn current_epoch_secs() -> i64 {
    Timestamp::now().as_second()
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

/// Return whether `value` is a 40-character hexadecimal Git commit SHA.
#[must_use]
pub fn is_sha40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extract the first standalone 40-character lowercase hex Git revision from a flake URI.
#[must_use]
pub fn extract_flake_rev(flake: &str) -> Option<&str> {
    flake
        .split(|c: char| !c.is_ascii_hexdigit())
        .find(|seg| seg.len() == 40 && seg.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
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
pub fn detect_runlog_uuid(fd_path: impl AsRef<Path>) -> Option<String> {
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

/// Format an elapsed duration concisely (e.g. `17s`, `2m 5s`, `1h 3m`).
#[must_use]
pub fn format_duration(total_secs: u64) -> String {
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let minutes = total_secs / 60;
    let rem = total_secs % 60;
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
pub fn utc_now_iso(now_secs: i64) -> String {
    Timestamp::from_second(now_secs)
        .unwrap_or(Timestamp::UNIX_EPOCH)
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
///
/// `carbon` hosts Hydra and the NATS deploy server, so it is ordered last to let peer
/// hosts finish switching before the control plane restarts.
#[must_use]
pub fn extract_host_builds(builds_json: &Value) -> Vec<HostBuild> {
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
pub fn format_status_description(
    gh_state: DeploymentState,
    phase: Option<&DeployPhase>,
    host: Option<&str>,
    store_path: &str,
    duration_seconds: Option<u64>,
) -> String {
    let short_hash = short_store_hash(store_path);
    let target = non_empty(host).map_or_else(String::new, |h| format!(" on {h}"));
    let dur = duration_seconds.map(format_duration);

    let text = match (gh_state, phase) {
        (DeploymentState::InProgress, Some(DeployPhase::WaitingForPeers)) => {
            "Waiting for peers to finish deploying".to_owned()
        }
        (DeploymentState::InProgress, Some(DeployPhase::Realising)) => {
            format!("Realising closure{target}")
        }
        (DeploymentState::InProgress, Some(DeployPhase::Switching)) => {
            format!("Running nixos-rebuild switch{target}")
        }
        (DeploymentState::InProgress, _) => format!("Deploying {short_hash}{target}"),
        (DeploymentState::Success, Some(DeployPhase::Succeeded)) => dur.map_or_else(
            || format!("Activated {short_hash}{target}"),
            |d| format!("Activated {short_hash}{target} ({d})"),
        ),
        (DeploymentState::Success, _) => format!("Active: {short_hash}{target}"),
        (DeploymentState::Failure, Some(DeployPhase::FailedRealise)) => {
            format!("Failed to realise closure{target}")
        }
        (DeploymentState::Failure, Some(DeployPhase::FailedSwitch)) => {
            format!("nixos-rebuild switch failed{target}")
        }
        (DeploymentState::Failure, _) => format!("Deployment failed{target}"),
        _ => format!("{gh_state}: {short_hash}{target}"),
    };
    truncate_description(&text, 140)
}

fn format_links_markdown(meta: &DeployMeta, switch_log_url: Option<&str>) -> Vec<String> {
    [
        ("Hydra Build", non_empty(meta.environment_url.as_deref())),
        ("Hydra RunCommand Log", non_empty(meta.log_url.as_deref())),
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
    gh_state: ActionableState,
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
    let phase = log_data.and_then(|d| d.phase.as_ref());
    let duration = log_data.and_then(DeployLog::duration_seconds);
    let title = format_status_description(
        gh_state.deployment_state(),
        phase,
        (!host.is_empty()).then_some(host),
        store_path,
        duration,
    );

    let mut summary_lines = vec![
        format!("- **Host:** `{host}`"),
        format!("- **Status:** {}", gh_state.label()),
    ];
    if let Some(p) = phase {
        summary_lines.push(format!("- **Phase:** `{p}`"));
    }
    if let Some(secs) = duration {
        summary_lines.push(format!("- **Duration:** {}", format_duration(secs)));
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
    let overhead = format!("### Closure diff\n\n{note}\n\n````text\n\n````")
        .chars()
        .count();
    let limit = MAX_CHECK_OUTPUT_TEXT_CHARS
        .saturating_sub(overhead)
        .min(MAX_DIFF_SECTION_CHARS);
    let diff_section = log_data.and_then(|d| d.diff.as_deref()).map_or_else(
        || "_Unavailable._".to_owned(),
        |raw| {
            let cleaned = strip_ansi(raw);
            let trimmed_raw = cleaned.trim();
            if trimmed_raw.is_empty() {
                return "_No package changes._".to_owned();
            }
            let trimmed = tail_chars(trimmed_raw, limit);
            if trimmed.is_empty() {
                "_Truncated._".to_owned()
            } else {
                markdown_code_block(&trimmed, "text")
            }
        },
    );

    let mut text = format!("### Closure diff\n\n{diff_section}{note}");
    if text.chars().count() > MAX_CHECK_OUTPUT_TEXT_CHARS {
        text = tail_chars(&text, MAX_CHECK_OUTPUT_TEXT_CHARS);
    }

    CheckOutput {
        title,
        summary: summary_lines.join("\n"),
        text: Some(text),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    const SAMPLE_UUID: &str = "123e4567-e89b-12d3-a456-426614174000";
    const HYDRA_URL: &str = "https://hydra.ts.rasor.us";
    const DEPLOY_LOGS_URL: &str = "https://deploy-logs.ts.rasor.us";

    #[test]
    fn test_extract_flake_rev_requires_boundaries() {
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        assert_eq!(
            extract_flake_rev(&format!("github:owner/repo/{sha}?narHash=sha256-deadbeef")),
            Some(sha)
        );
        // 64-char hex digest must not match as a 40-char commit SHA.
        let digest = "0123456789abcdef".repeat(4);
        assert_eq!(
            extract_flake_rev(&format!("github:owner/repo/{digest}")),
            None
        );
        assert_eq!(
            extract_flake_rev(&format!("?ref={digest}&rev={sha}")),
            Some(sha)
        );
    }

    #[test]
    fn test_format_duration_variants() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(17), "17s");
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(125), "2m 5s");
        assert_eq!(format_duration(3600), "1h");
        assert_eq!(format_duration(3780), "1h 3m");
    }

    #[test]
    fn test_host_validation_helpers() {
        assert!(is_host_meta_key("host_carbon"));
        assert!(!is_host_meta_key("dep_100"));
        assert!(is_safe_host("azalea-1.local"));
        assert!(!is_safe_host(".."));
        assert!(!is_safe_host("a/b"));
    }

    #[test]
    fn test_detect_runlog_uuid() {
        let tmp = TempDir::new().expect("tempdir");
        let link_uuid = tmp.path().join("fd-uuid");
        std::os::unix::fs::symlink(
            format!("/var/lib/hydra/runcommand-logs/12/{SAMPLE_UUID}"),
            &link_uuid,
        )
        .expect("symlink");
        assert_eq!(detect_runlog_uuid(&link_uuid).as_deref(), Some(SAMPLE_UUID));

        let link_pts = tmp.path().join("fd-pts");
        std::os::unix::fs::symlink("/dev/pts/0", &link_pts).expect("symlink");
        assert_eq!(detect_runlog_uuid(&link_pts), None);
        assert_eq!(detect_runlog_uuid(tmp.path().join("missing")), None);

        assert_eq!(
            build_runlog_url(HYDRA_URL, 900, Some(SAMPLE_UUID)),
            format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}")
        );
        assert_eq!(
            build_runlog_url(HYDRA_URL, 900, None),
            format!("{HYDRA_URL}/build/900#tabs-runcommandlogs")
        );
    }

    #[test]
    fn test_truncation_and_ansi_stripping() {
        let desc = truncate_description(&"word ".repeat(80), 140);
        assert!(desc.chars().count() <= 140);
        assert!(desc.ends_with("..."));

        assert_eq!(
            strip_ansi("\x1b[32mhello\x1b[0m \x1b[1;31mworld\x1b[0m"),
            "hello world"
        );
        assert_eq!(
            strip_ansi("\x1b]8;;https://example.com\x07link\x1b]8;;\x07"),
            "link"
        );
        assert_eq!(
            safe_http_url(Some("https://hydra.ts.rasor.us/build/1")),
            Some("https://hydra.ts.rasor.us/build/1")
        );
        assert_eq!(safe_http_url(Some("javascript:alert(1)")), None);
        assert_eq!(safe_http_url(Some("https://")), None);
    }

    #[test]
    fn test_format_check_output_sanitizes_and_fences() {
        let meta = DeployMeta {
            host: Some("azalea".to_owned()),
            store_path: Some("/nix/store/aaaaaaaa11111111-nixos-system-azalea".to_owned()),
            log_url: Some(format!("{HYDRA_URL}/build/900/runcommandlog/{SAMPLE_UUID}")),
            environment_url: Some(format!("{HYDRA_URL}/build/901")),
            ..Default::default()
        };
        let log_data = DeployLog {
            phase: Some(DeployPhase::Succeeded),
            started_at: Some(1000),
            finished_at: Some(1017),
            diff: Some(format!(
                "\x1b[32m[U+]\x1b[0m ```breakout```\n{}",
                "pkg-a 1 -> 2\n".repeat(6000)
            )),
            log: Some(format!(
                "\x1b[31mSENSITIVE_JOURNAL_LINE\x1b[0m {}",
                "activating unit...\n".repeat(5000)
            )),
            ..Default::default()
        };
        let switch_log_url = format!("{DEPLOY_LOGS_URL}/azalea/100");
        let output = format_check_output(
            &meta,
            ActionableState::Success,
            Some(&log_data),
            false,
            Some(&switch_log_url),
        );
        let text = output.text.expect("text present");
        assert!(!text.contains("\x1b["));
        assert!(!text.contains("SENSITIVE_JOURNAL_LINE"));
        assert!(!text.contains("Deploy switch log"));
        assert!(!text.contains("activating unit"));
        assert!(text.chars().count() <= MAX_CHECK_OUTPUT_TEXT_CHARS);
        assert!(output.title.contains("17s"));
        assert!(output.summary.contains(meta.log_url.as_deref().unwrap()));
        assert!(
            output
                .summary
                .contains(meta.environment_url.as_deref().unwrap())
        );
        assert!(output.summary.contains(&switch_log_url));
        assert!(text.contains(&switch_log_url));

        let fenced_output = format_check_output(
            &meta,
            ActionableState::Success,
            Some(&DeployLog {
                phase: Some(DeployPhase::Succeeded),
                started_at: Some(1000),
                finished_at: Some(1002),
                diff: Some("line 1\n```\nline 2".to_owned()),
                log: Some("SECRET_LOG_DATA".to_owned()),
                ..Default::default()
            }),
            false,
            Some(&switch_log_url),
        );
        let fenced_text = fenced_output.text.expect("fenced text present");
        assert!(fenced_text.contains("````text\nline 1\n```\nline 2\n````"));
        assert!(!fenced_text.contains("SECRET_LOG_DATA"));

        let missing_diff = format_check_output(
            &meta,
            ActionableState::InProgress,
            Some(&DeployLog::default()),
            false,
            None,
        );
        assert!(missing_diff.text.expect("text").contains("_Unavailable._"));
        let empty_diff = format_check_output(
            &meta,
            ActionableState::InProgress,
            Some(&DeployLog {
                diff: Some(String::new()),
                ..Default::default()
            }),
            false,
            None,
        );
        assert!(
            empty_diff
                .text
                .expect("text")
                .contains("_No package changes._")
        );
    }

    #[test]
    fn test_format_status_description_failure_phases() {
        let store_path = "/nix/store/cccccccc11111111-nixos-system-carbon";
        assert_eq!(
            format_status_description(
                DeploymentState::Failure,
                Some(&DeployPhase::FailedRealise),
                Some("azalea"),
                store_path,
                None
            ),
            "Failed to realise closure on azalea"
        );
        assert_eq!(
            format_status_description(
                DeploymentState::Failure,
                Some(&DeployPhase::FailedSwitch),
                Some("azalea"),
                store_path,
                None
            ),
            "nixos-rebuild switch failed on azalea"
        );
    }
}
