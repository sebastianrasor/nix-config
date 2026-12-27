//! Antigravity lifecycle hook handler for pooled Jujutsu workspaces.

use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

use crate::pool::{
    Lease, PoolConfig, compact_workspace_status, discover_canonical_repos, expand_tilde,
    is_canonical_jj_repo, leases_for_conversation, list_leases, normalize_path,
    parse_slot_dir_name, release_parked_for_conversation,
};

const JJ_READONLY_SINGLE: &[&str] = &[
    "diff",
    "evolog",
    "help",
    "interdiff",
    "log",
    "root",
    "show",
    "st",
    "status",
    "version",
];

const JJ_READONLY_PAIRS: &[(&str, &str)] = &[
    ("bookmark", "list"),
    ("config", "get"),
    ("config", "list"),
    ("config", "path"),
    ("file", "annotate"),
    ("file", "list"),
    ("file", "show"),
    ("git", "remote"),
    ("op", "diff"),
    ("op", "log"),
    ("op", "show"),
    ("operation", "diff"),
    ("operation", "log"),
    ("operation", "show"),
    ("sparse", "list"),
    ("tag", "list"),
    ("workspace", "list"),
    ("workspace", "root"),
];

const GIT_MUTATING_SUBCOMMANDS: &[&str] = &[
    "add",
    "am",
    "apply",
    "checkout",
    "cherry-pick",
    "clean",
    "commit",
    "merge",
    "mv",
    "pull",
    "push",
    "rebase",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
];

fn infer_event(payload: &Value) -> &str {
    if let Some(name) = payload
        .get("hookEventName")
        .or_else(|| payload.get("hook_event_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return name;
    }
    if payload.get("toolCall").is_some() {
        return "PreToolUse";
    }
    if payload.get("fullyIdle").is_some() || payload.get("terminationReason").is_some() {
        return "Stop";
    }
    if payload.get("invocationNum").is_some() {
        return "PreInvocation";
    }
    "SessionStart"
}

fn inside_jj_workspace(path: &Path, stop_at: &Path) -> bool {
    let mut cur = normalize_path(path);
    let stop = normalize_path(stop_at);
    loop {
        if cur.join(".jj").exists() {
            return true;
        }
        if cur == stop {
            return false;
        }
        if !cur.pop() {
            return false;
        }
    }
}

fn is_umbrella_session(payload: &Value, config: &PoolConfig) -> bool {
    let root = normalize_path(&config.root);
    if root.join(".jj").exists() {
        return false;
    }

    let ws_paths: Vec<PathBuf> = payload
        .get("workspacePaths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| normalize_path(Path::new(s)))
        .collect();

    if let Some(cwd_str) = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let cwd = normalize_path(Path::new(cwd_str));
        if cwd == root {
            return true;
        }
        return ws_paths.contains(&root) && !inside_jj_workspace(&cwd, &root);
    }

    ws_paths.contains(&root) && ws_paths.iter().all(|p| !inside_jj_workspace(p, &root))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetClass {
    Canonical { repo: String },
    Slot { repo: String, slot: u32 },
}

fn classify_target_path(path: &Path, config: &PoolConfig) -> Option<TargetClass> {
    let resolved = normalize_path(path);
    let wt_root = normalize_path(&config.worktrees_dir());
    if let Ok(rel) = resolved.strip_prefix(&wt_root) {
        let mut comps = rel.components();
        let repo = comps.next()?.as_os_str().to_str()?.to_owned();
        let slot_name = comps.next()?.as_os_str().to_str()?;
        let slot = parse_slot_dir_name(slot_name)?;
        return Some(TargetClass::Slot { repo, slot });
    }

    let root = normalize_path(&config.root);
    if let Ok(rel) = resolved.strip_prefix(&root) {
        let first = rel.components().next()?.as_os_str().to_str()?;
        let candidate = root.join(first);
        if is_canonical_jj_repo(&candidate) {
            return Some(TargetClass::Canonical {
                repo: first.to_owned(),
            });
        }
    }
    None
}

fn deny_message(
    class: &TargetClass,
    conv_id: &str,
    owned: Option<&Lease>,
    slot_owner: Option<&str>,
    config: &PoolConfig,
) -> String {
    let repo = match class {
        TargetClass::Canonical { repo } | TargetClass::Slot { repo, .. } => repo.as_str(),
    };
    let guidance = owned.map_or_else(
        || format!("Claim an isolated workspace first: agy-ws claim {repo} --conv {conv_id}"),
        |lease| {
            format!(
                "Use your already-leased workspace for {repo}: {}",
                lease.path
            )
        },
    );

    match class {
        TargetClass::Canonical { .. } => format!(
            "Do not modify the shared canonical jj repo {} directly (multiple concurrent sessions share it). {guidance}",
            config.repo_dir(repo).display()
        ),
        TargetClass::Slot { slot, .. } => slot_owner.map_or_else(
            || format!("Pool slot {repo}/slot-{slot} is not leased to this conversation. {guidance}"),
            |owner| {
                let short = &owner[..owner.len().min(8)];
                format!(
                    "Pool slot {repo}/slot-{slot} is currently leased by another conversation ({short}). {guidance}"
                )
            },
        ),
    }
}

fn check_path_access(target: &Path, conv_id: &str, config: &PoolConfig) -> Option<String> {
    let class = classify_target_path(target, config)?;
    let repo = match &class {
        TargetClass::Canonical { repo } | TargetClass::Slot { repo, .. } => repo.as_str(),
    };
    let owned = leases_for_conversation(config, conv_id)
        .into_iter()
        .find(|l| l.repo == repo);

    match &class {
        TargetClass::Canonical { .. } => {
            Some(deny_message(&class, conv_id, owned.as_ref(), None, config))
        }
        TargetClass::Slot { slot, .. } => {
            let slot_lease = list_leases(config, Some(repo))
                .into_iter()
                .find(|l| l.slot == *slot);
            if slot_lease
                .as_ref()
                .is_some_and(|l| l.conversation_id == conv_id)
            {
                return None;
            }
            let holder = slot_lease.as_ref().map(|l| l.conversation_id.as_str());
            Some(deny_message(
                &class,
                conv_id,
                owned.as_ref(),
                holder,
                config,
            ))
        }
    }
}

fn split_shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if escape {
            buf.push(ch);
            escape = false;
            i += 1;
            continue;
        }
        if ch == '\\' && !in_single {
            buf.push(ch);
            escape = true;
            i += 1;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            buf.push(ch);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if i + 1 < chars.len()
                && ((ch == '&' && chars[i + 1] == '&') || (ch == '|' && chars[i + 1] == '|'))
            {
                let seg = buf.trim().to_owned();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                buf.clear();
                i += 2;
                continue;
            }
            if ch == ';' || ch == '\n' {
                let seg = buf.trim().to_owned();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                buf.clear();
                i += 1;
                continue;
            }
        }
        buf.push(ch);
        i += 1;
    }

    let tail = buf.trim().to_owned();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn strip_env_prefix(tokens: &[String]) -> &[String] {
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if tok == "env" || is_env_assignment(tok) {
            idx += 1;
        } else {
            break;
        }
    }
    &tokens[idx..]
}

fn resolve_arg_dir(raw: &str, cur_dir: &Path, home: &Path) -> PathBuf {
    let expanded = expand_tilde(Path::new(raw), home);
    if expanded.is_absolute() {
        normalize_path(&expanded)
    } else {
        normalize_path(&cur_dir.join(expanded))
    }
}

fn jj_command_target_and_mutating(
    tokens: &[String],
    cur_dir: &Path,
    home: &Path,
) -> (PathBuf, bool) {
    let mut target_dir = cur_dir.to_path_buf();
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 1;
    let opts_with_value = [
        "-R",
        "--repository",
        "--config",
        "--config-file",
        "--color",
        "--at-op",
        "--at-operation",
    ];

    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if (tok == "-R" || tok == "--repository") && i + 1 < tokens.len() {
            target_dir = resolve_arg_dir(&tokens[i + 1], cur_dir, home);
            i += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("-R").filter(|r| !r.is_empty()) {
            target_dir = resolve_arg_dir(rest, cur_dir, home);
            i += 1;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--repository=") {
            target_dir = resolve_arg_dir(rest, cur_dir, home);
            i += 1;
            continue;
        }
        if opts_with_value.contains(&tok) && i + 1 < tokens.len() {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        positional.push(tok);
        if positional.len() >= 3 {
            break;
        }
        i += 1;
    }

    let Some(&first) = positional.first() else {
        return (target_dir, false);
    };
    if JJ_READONLY_SINGLE.contains(&first) {
        return (target_dir, false);
    }
    if positional.len() >= 2 && JJ_READONLY_PAIRS.contains(&(first, positional[1])) {
        if first == "git" && positional[1] == "remote" {
            return (target_dir, positional.get(2) != Some(&"list"));
        }
        return (target_dir, false);
    }
    (target_dir, true)
}

fn git_command_target_and_mutating(
    tokens: &[String],
    cur_dir: &Path,
    home: &Path,
) -> (PathBuf, bool) {
    let mut target_dir = cur_dir.to_path_buf();
    let mut subcmd: Option<&str> = None;
    let mut i = 1;

    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "-C" && i + 1 < tokens.len() {
            target_dir = resolve_arg_dir(&tokens[i + 1], cur_dir, home);
            i += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("-C").filter(|r| !r.is_empty()) {
            target_dir = resolve_arg_dir(rest, cur_dir, home);
            i += 1;
            continue;
        }
        if (tok == "-c" || tok == "--git-dir" || tok == "--work-tree") && i + 1 < tokens.len() {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        subcmd = Some(tok);
        break;
    }

    let is_mutating = subcmd.is_some_and(|s| GIT_MUTATING_SUBCOMMANDS.contains(&s));
    (target_dir, is_mutating)
}

fn handle_pre_tool_use(payload: &Value, config: &PoolConfig) -> Option<String> {
    let tool_call = payload.get("toolCall")?;
    let name = tool_call.get("name").and_then(Value::as_str)?;
    let args = tool_call.get("args")?;
    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let home = env::var_os("HOME")
        .map_or_else(|| PathBuf::from("/var/lib/antigravity/home"), PathBuf::from);
    let base_cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || normalize_path(&config.root),
            |s| normalize_path(Path::new(s)),
        );

    if matches!(
        name,
        "write_file"
            | "edit_file"
            | "write_to_file"
            | "replace_file_content"
            | "multi_replace_file_content"
    ) {
        let raw_path = args
            .get("Path")
            .or_else(|| args.get("TargetFile"))
            .or_else(|| args.get("file_path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let target = resolve_arg_dir(raw_path, &base_cwd, &home);
        let reason = check_path_access(&target, conv_id, config)?;
        return Some(json!({ "decision": "deny", "reason": reason }).to_string());
    }

    if name == "run_command" {
        let cmd = args
            .get("CommandLine")
            .or_else(|| args.get("command"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())?;
        let mut cur_dir = args
            .get("Cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map_or_else(|| base_cwd.clone(), |s| normalize_path(Path::new(s)));

        for segment in split_shell_segments(cmd) {
            let Some(raw_tokens) = shlex::split(&segment) else {
                continue;
            };
            let tokens = strip_env_prefix(&raw_tokens);
            let Some(first) = tokens.first() else {
                continue;
            };
            let prog = Path::new(first)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(first.as_str());
            if prog == "agy-ws" {
                continue;
            }
            if prog == "cd" {
                if let Some(dest) = tokens.get(1)
                    && !dest.starts_with('-')
                    && !dest
                        .chars()
                        .any(|c| matches!(c, '$' | '`' | '*' | '?' | '['))
                {
                    cur_dir = resolve_arg_dir(dest, &cur_dir, &home);
                }
                continue;
            }
            if prog == "jj" {
                let (target_dir, is_mutating) =
                    jj_command_target_and_mutating(tokens, &cur_dir, &home);
                if is_mutating && let Some(reason) = check_path_access(&target_dir, conv_id, config)
                {
                    return Some(json!({ "decision": "deny", "reason": reason }).to_string());
                }
            } else if prog == "git" {
                let (target_dir, is_mutating) =
                    git_command_target_and_mutating(tokens, &cur_dir, &home);
                if is_mutating && let Some(reason) = check_path_access(&target_dir, conv_id, config)
                {
                    return Some(json!({ "decision": "deny", "reason": reason }).to_string());
                }
            }
        }
    }

    None
}

fn build_orientation_message(conv_id: &str, config: &PoolConfig) -> String {
    let repos = discover_canonical_repos(config);
    let leases = leases_for_conversation(config, conv_id);
    let mut lines = Vec::new();

    if leases.is_empty() {
        let repo_hint = if repos.is_empty() {
            "jj repos".to_owned()
        } else {
            repos.join(", ")
        };
        lines.push(format!(
            "Workspace pool active (conversation {conv_id}; canonical jj repos: {repo_hint}). \
             Read files in {}/<repo> freely, but never edit or run mutating `jj` commands in the \
             canonical checkout. Before editing a jj repo, claim an isolated workspace with \
             `agy-ws claim <repo> --conv {conv_id}` and work inside the returned path; after \
             parking `@` on `main@origin`, release it with `agy-ws release <repo> --conv {conv_id}`.",
            config.root.display()
        ));
    } else {
        lines.push(format!(
            "Leased jj workspace(s) for conversation {conv_id}:"
        ));
        for lease in &leases {
            let suffix = compact_workspace_status(Path::new(&lease.path))
                .map_or_else(String::new, |s| format!(" [{s}]"));
            lines.push(format!(
                "- {}: {} ({}){suffix}",
                lease.repo, lease.path, lease.workspace_name
            ));
        }
        lines.push(format!(
            "Do all edits and `jj` commands inside your leased workspace path. After parking `@` on \
             `main@origin`, release it with `agy-ws release <repo> --conv {conv_id}`."
        ));
    }

    lines.join("\n")
}

fn transcript_compacted_after(payload: &Value, marker_mtime: f64) -> bool {
    let Some(tpath) = payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let Ok(meta) = fs::metadata(tpath) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(dur) = modified.duration_since(UNIX_EPOCH) else {
        return false;
    };
    if dur.as_secs_f64() <= marker_mtime {
        return false;
    }
    fs::read(tpath).is_ok_and(|bytes| bytes.windows(12).any(|w| w == b"\"CHECKPOINT\""))
}

fn handle_orientation(event: &str, payload: &Value, config: &PoolConfig) -> Value {
    let Some(conv_id) = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({});
    };
    if event == "PreInvocation"
        && payload
            .get("invocationNum")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            != 0
    {
        return json!({});
    }

    let msg = build_orientation_message(conv_id, config);
    let seen_dir = config.state_dir.join("hook-seen");
    let seen_file = seen_dir.join(format!("{conv_id}.txt"));

    if event == "PreInvocation"
        && let Ok(prev) = fs::read_to_string(&seen_file)
    {
        let mtime = fs::metadata(&seen_file)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64());
        if prev == msg && !transcript_compacted_after(payload, mtime) {
            return json!({});
        }
    }

    if fs::create_dir_all(&seen_dir).is_ok() {
        let _ = fs::write(&seen_file, &msg);
    }

    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": msg
                }
            }
        ]
    })
}

fn handle_stop(payload: &Value, config: &PoolConfig) -> Value {
    let fully_idle = payload
        .get("fullyIdle")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if fully_idle
        && let Some(conv_id) = payload
            .get("conversationId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let _ = release_parked_for_conversation(config, conv_id);
    }
    json!({})
}

/// Process one Antigravity hook JSON payload.
///
/// Returns `Some(stdout_line)` to print, or `None` for empty stdout (neutral `PreToolUse`).
#[must_use]
pub fn handle_hook_payload(payload: &Value, config: &PoolConfig) -> Option<String> {
    let event = infer_event(payload);
    if !is_umbrella_session(payload, config) {
        return (event != "PreToolUse").then(|| "{}".to_owned());
    }

    match event {
        "PreToolUse" => handle_pre_tool_use(payload, config),
        "SessionStart" | "PreInvocation" => {
            Some(handle_orientation(event, payload, config).to_string())
        }
        "Stop" => Some(handle_stop(payload, config).to_string()),
        _ => Some("{}".to_owned()),
    }
}

#[must_use]
pub fn run_hook_stdin(config: &PoolConfig) -> i32 {
    let mut raw = String::new();
    if io::stdin().read_to_string(&mut raw).is_err() || raw.trim().is_empty() {
        return 0;
    }
    let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
        return 0;
    };
    if !payload.is_object() {
        return 0;
    }
    if let Some(out) = handle_hook_payload(&payload, config) {
        println!("{out}");
    }
    0
}
