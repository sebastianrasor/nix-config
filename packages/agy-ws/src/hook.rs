//! Antigravity lifecycle hook handler for pooled Jujutsu workspaces.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::pool::{
    ConversationId, Lease, RepoName, WorkspacePool, compact_workspace_status, expand_tilde,
    home_dir, is_canonical_jj_repo, normalize_path, parse_slot_dir_name,
};

/// Maximum age of cached per-conversation orientation markers before sweeping (7 days).
const HOOK_SEEN_MAX_AGE: Duration = Duration::from_hours(7 * 24);
/// Maximum nesting depth when unwrapping `sh -c` / `bash -c` invocations.
const MAX_SHELL_UNWRAP_DEPTH: usize = 3;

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

/// Output produced by [`handle_hook_payload`].
///
/// Antigravity treats `{}` on `PreToolUse` as a deny with no reason; a neutral
/// pass-through MUST emit empty stdout (`HookOutput::Neutral`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutput {
    /// Emit nothing on stdout (neutral `PreToolUse` pass-through).
    Neutral,
    /// Emit a single JSON line on stdout.
    Json(Value),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookPayload {
    #[serde(alias = "hook_event_name")]
    hook_event_name: Option<String>,
    conversation_id: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    workspace_paths: Vec<String>,
    transcript_path: Option<String>,
    invocation_num: Option<u64>,
    fully_idle: Option<bool>,
    termination_reason: Option<String>,
    tool_call: Option<ToolCall>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolCall {
    name: Option<String>,
    #[serde(default)]
    args: ToolArgs,
}

#[derive(Debug, Default, Deserialize)]
struct ToolArgs {
    #[serde(rename = "Path", alias = "TargetFile", alias = "file_path")]
    path: Option<String>,
    #[serde(rename = "CommandLine", alias = "command")]
    command_line: Option<String>,
    #[serde(rename = "Cwd")]
    cwd: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookEvent {
    SessionStart,
    PreInvocation,
    PreToolUse,
    Stop,
    Other,
}

#[derive(Debug, Serialize, Deserialize)]
struct SeenMarker {
    message: String,
    checkpoint_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetClass {
    Canonical { repo: RepoName },
    Slot { repo: RepoName, slot: NonZeroU32 },
}

fn infer_event(payload: &HookPayload) -> HookEvent {
    if let Some(name) = payload.hook_event_name.as_deref().filter(|s| !s.is_empty()) {
        return match name {
            "SessionStart" => HookEvent::SessionStart,
            "PreInvocation" => HookEvent::PreInvocation,
            "PreToolUse" => HookEvent::PreToolUse,
            "Stop" => HookEvent::Stop,
            _ => HookEvent::Other,
        };
    }
    if payload.tool_call.is_some() {
        return HookEvent::PreToolUse;
    }
    if payload.fully_idle.is_some() || payload.termination_reason.is_some() {
        return HookEvent::Stop;
    }
    if payload.invocation_num.is_some() {
        return HookEvent::PreInvocation;
    }
    HookEvent::SessionStart
}

fn inside_jj_workspace(path: &Path, stop_at: &Path) -> bool {
    let mut cur = normalize_path(path);
    let stop = normalize_path(stop_at);
    loop {
        if cur.join(".jj").exists() {
            return true;
        }
        if cur == stop || !cur.pop() {
            return false;
        }
    }
}

fn is_umbrella_session(payload: &HookPayload, pool: &WorkspacePool) -> bool {
    let root = normalize_path(pool.config().root());
    if root.join(".jj").exists() {
        return false;
    }

    let ws_paths: Vec<PathBuf> = payload
        .workspace_paths
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| normalize_path(Path::new(s)))
        .collect();

    if let Some(cwd_str) = payload.cwd.as_deref().filter(|s| !s.is_empty()) {
        let cwd = normalize_path(Path::new(cwd_str));
        if cwd == root {
            return true;
        }
        return ws_paths.contains(&root) && !inside_jj_workspace(&cwd, &root);
    }

    ws_paths.contains(&root) && ws_paths.iter().all(|p| !inside_jj_workspace(p, &root))
}

fn classify_target_path(path: &Path, pool: &WorkspacePool) -> Option<TargetClass> {
    let resolved = normalize_path(path);
    let wt_root = normalize_path(&pool.config().worktrees_dir());
    if let Ok(rel) = resolved.strip_prefix(&wt_root) {
        let mut comps = rel.components();
        let repo_str = comps.next()?.as_os_str().to_str()?;
        let slot_name = comps.next()?.as_os_str().to_str()?;
        let repo = RepoName::parse(repo_str).ok()?;
        let slot = parse_slot_dir_name(slot_name)?;
        return Some(TargetClass::Slot { repo, slot });
    }

    let root = normalize_path(pool.config().root());
    if let Ok(rel) = resolved.strip_prefix(&root) {
        let first = rel.components().next()?.as_os_str().to_str()?;
        let repo = RepoName::parse(first).ok()?;
        let candidate = root.join(repo.as_str());
        if is_canonical_jj_repo(&candidate) {
            return Some(TargetClass::Canonical { repo });
        }
    }
    None
}

fn deny_message(
    class: &TargetClass,
    conv_id: &ConversationId,
    owned: Option<&Lease>,
    slot_holder: Option<&ConversationId>,
    pool: &WorkspacePool,
) -> String {
    let repo = match class {
        TargetClass::Canonical { repo } | TargetClass::Slot { repo, .. } => repo,
    };
    let guidance = owned.map_or_else(
        || format!("Claim an isolated workspace first: agy-ws claim {repo} --conv {conv_id}"),
        |lease| {
            format!(
                "Use your already-leased workspace for {repo}: {}",
                lease.path.display()
            )
        },
    );

    match class {
        TargetClass::Canonical { .. } => format!(
            "Do not modify the shared canonical jj repo {} directly (multiple concurrent sessions share it). {guidance}",
            pool.config().repo_dir(repo).display()
        ),
        TargetClass::Slot { slot, .. } => slot_holder.map_or_else(
            || {
                format!(
                    "Pool slot {repo}/slot-{slot} is not leased to this conversation. {guidance}"
                )
            },
            |holder| {
                format!(
                    "Pool slot {repo}/slot-{slot} is currently leased by another conversation ({}). {guidance}",
                    holder.short()
                )
            },
        ),
    }
}

fn check_path_access(
    target: &Path,
    conv_id: &ConversationId,
    pool: &WorkspacePool,
) -> Option<String> {
    let class = classify_target_path(target, pool)?;
    let repo = match &class {
        TargetClass::Canonical { repo } | TargetClass::Slot { repo, .. } => repo,
    };
    let owned = pool
        .leases_for(conv_id)
        .into_iter()
        .find(|l| &l.repo == repo);

    match &class {
        TargetClass::Canonical { .. } => {
            Some(deny_message(&class, conv_id, owned.as_ref(), None, pool))
        }
        TargetClass::Slot { slot, .. } => {
            let slot_lease = pool
                .leases(Some(repo))
                .into_iter()
                .find(|l| l.slot == *slot);
            if slot_lease
                .as_ref()
                .is_some_and(|l| &l.conversation_id == conv_id)
            {
                return None;
            }
            let holder = slot_lease.as_ref().map(|l| &l.conversation_id);
            Some(deny_message(&class, conv_id, owned.as_ref(), holder, pool))
        }
    }
}

/// Split a shell command into individual simple-command segments across `&&`, `||`, `;`, `|`,
/// `&`, newlines, and subshell parentheses `(`, `)`.
fn split_shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut buf = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;

    let flush = |buf: &mut String, segments: &mut Vec<String>| {
        let seg = buf.trim().to_owned();
        if !seg.is_empty() {
            segments.push(seg);
        }
        buf.clear();
    };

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
                flush(&mut buf, &mut segments);
                i += 2;
                continue;
            }
            if matches!(ch, ';' | '\n' | '|' | '&' | '(' | ')') {
                flush(&mut buf, &mut segments);
                i += 1;
                continue;
            }
        }
        buf.push(ch);
        i += 1;
    }

    flush(&mut buf, &mut segments);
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

/// Strip leading `VAR=val`, `env`, `command`, `exec`, `nice`, `nohup`, and `timeout` wrappers,
/// returning the effective directory (respecting `env -C` / `--chdir`) and remaining tokens.
fn strip_command_wrappers<'a>(
    tokens: &'a [String],
    cur_dir: &Path,
    home: &Path,
) -> (PathBuf, &'a [String]) {
    let mut effective_dir = cur_dir.to_path_buf();
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        let prog = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok);
        match prog {
            "command" | "exec" | "nohup" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if tokens[idx] == "--" {
                        idx += 1;
                        break;
                    }
                    idx += 1;
                }
            }
            "env" => {
                idx += 1;
                while idx < tokens.len() {
                    let arg = tokens[idx].as_str();
                    if arg == "--" {
                        idx += 1;
                        break;
                    }
                    if matches!(arg, "-C" | "--chdir") && idx + 1 < tokens.len() {
                        effective_dir = resolve_arg_dir(&tokens[idx + 1], &effective_dir, home);
                        idx += 2;
                    } else if let Some(dir) = arg
                        .strip_prefix("--chdir=")
                        .or_else(|| arg.strip_prefix("-C").filter(|s| !s.is_empty()))
                    {
                        effective_dir = resolve_arg_dir(dir, &effective_dir, home);
                        idx += 1;
                    } else if matches!(arg, "-u" | "--unset") && idx + 1 < tokens.len() {
                        idx += 2;
                    } else if arg.starts_with('-') || is_env_assignment(arg) {
                        idx += 1;
                    } else {
                        break;
                    }
                }
            }
            "nice" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if matches!(tokens[idx].as_str(), "-n" | "--adjustment")
                        && idx + 1 < tokens.len()
                    {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                }
            }
            "timeout" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    if matches!(
                        tokens[idx].as_str(),
                        "-k" | "--kill-after" | "-s" | "--signal"
                    ) && idx + 1 < tokens.len()
                    {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                }
                // Skip duration positional argument.
                if idx < tokens.len() {
                    idx += 1;
                }
            }
            _ => break,
        }
    }
    (effective_dir, &tokens[idx..])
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
        if (tok == "--git-dir" || tok == "--work-tree") && i + 1 < tokens.len() {
            target_dir = resolve_arg_dir(&tokens[i + 1], cur_dir, home);
            i += 2;
            continue;
        }
        if let Some(rest) = tok
            .strip_prefix("--git-dir=")
            .or_else(|| tok.strip_prefix("--work-tree="))
        {
            target_dir = resolve_arg_dir(rest, cur_dir, home);
            i += 1;
            continue;
        }
        if tok == "-c" && i + 1 < tokens.len() {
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

fn extract_shell_c_script(tokens: &[String]) -> Option<&str> {
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "-c" || tok == "-lc" || tok == "-ec" || tok == "-ce" {
            return tokens.get(i + 1).map(String::as_str);
        }
        if tok == "--" || !tok.starts_with('-') {
            break;
        }
        i += 1;
    }
    None
}

fn check_shell_command(
    cmd: &str,
    start_dir: &Path,
    home: &Path,
    conv_id: &ConversationId,
    pool: &WorkspacePool,
    depth: usize,
) -> Option<String> {
    if depth > MAX_SHELL_UNWRAP_DEPTH {
        return None;
    }
    let mut cur_dir = start_dir.to_path_buf();

    for segment in split_shell_segments(cmd) {
        let Some(raw_tokens) = shlex::split(&segment) else {
            continue;
        };
        let (seg_dir, tokens) = strip_command_wrappers(&raw_tokens, &cur_dir, home);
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
            match tokens.get(1) {
                None => cur_dir = home.to_path_buf(),
                Some(dest)
                    if !dest.starts_with('-')
                        && !dest
                            .chars()
                            .any(|c| matches!(c, '$' | '`' | '*' | '?' | '[')) =>
                {
                    cur_dir = resolve_arg_dir(dest, &seg_dir, home);
                }
                _ => {}
            }
            continue;
        }
        if matches!(prog, "sh" | "bash" | "zsh" | "dash")
            && let Some(inner) = extract_shell_c_script(tokens)
            && let Some(reason) =
                check_shell_command(inner, &seg_dir, home, conv_id, pool, depth + 1)
        {
            return Some(reason);
        }
        if prog == "jj" {
            let (target_dir, is_mutating) = jj_command_target_and_mutating(tokens, &seg_dir, home);
            if is_mutating && let Some(reason) = check_path_access(&target_dir, conv_id, pool) {
                return Some(reason);
            }
        } else if prog == "git" {
            let (target_dir, is_mutating) = git_command_target_and_mutating(tokens, &seg_dir, home);
            if is_mutating && let Some(reason) = check_path_access(&target_dir, conv_id, pool) {
                return Some(reason);
            }
        }
    }

    None
}

fn handle_pre_tool_use(payload: &HookPayload, pool: &WorkspacePool) -> HookOutput {
    let Some(tool_call) = &payload.tool_call else {
        return HookOutput::Neutral;
    };
    let Some(name) = tool_call.name.as_deref() else {
        return HookOutput::Neutral;
    };
    let Some(conv_id) = payload
        .conversation_id
        .as_deref()
        .and_then(|s| ConversationId::parse(s).ok())
    else {
        return HookOutput::Neutral;
    };

    let home = home_dir();
    let base_cwd = payload
        .cwd
        .as_deref()
        .filter(|s| !s.is_empty())
        .map_or_else(
            || normalize_path(pool.config().root()),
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
        let Some(raw_path) = tool_call.args.path.as_deref().filter(|s| !s.is_empty()) else {
            return HookOutput::Neutral;
        };
        let target = resolve_arg_dir(raw_path, &base_cwd, &home);
        if let Some(reason) = check_path_access(&target, &conv_id, pool) {
            return HookOutput::Json(json!({ "decision": "deny", "reason": reason }));
        }
        return HookOutput::Neutral;
    }

    if name == "run_command" {
        let Some(cmd) = tool_call
            .args
            .command_line
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            return HookOutput::Neutral;
        };
        let start_dir = tool_call
            .args
            .cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .map_or_else(|| base_cwd.clone(), |s| normalize_path(Path::new(s)));
        if let Some(reason) = check_shell_command(cmd, &start_dir, &home, &conv_id, pool, 0) {
            return HookOutput::Json(json!({ "decision": "deny", "reason": reason }));
        }
    }

    HookOutput::Neutral
}

fn build_orientation_message(conv_id: &ConversationId, pool: &WorkspacePool) -> String {
    let repos = pool.discover_repos();
    let leases = pool.leases_for(conv_id);
    let mut lines = Vec::new();

    if leases.is_empty() {
        let repo_hint = if repos.is_empty() {
            "jj repos".to_owned()
        } else {
            repos
                .iter()
                .map(RepoName::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!(
            "Workspace pool active (conversation {conv_id}; canonical jj repos: {repo_hint}). \
             Read files in {}/<repo> freely, but never edit or run mutating `jj` commands in the \
             canonical checkout. Before editing a jj repo, claim an isolated workspace with \
             `agy-ws claim <repo> --conv {conv_id}` and work inside the returned path; after \
             parking `@` on `main@origin`, release it with `agy-ws release <repo> --conv {conv_id}`.",
            pool.config().root().display()
        ));
    } else {
        lines.push(format!(
            "Leased jj workspace(s) for conversation {conv_id}:"
        ));
        for lease in &leases {
            let suffix = compact_workspace_status(&lease.path)
                .map_or_else(String::new, |s| format!(" [{s}]"));
            lines.push(format!(
                "- {}: {} ({}){suffix}",
                lease.repo,
                lease.path.display(),
                lease.workspace_name
            ));
        }
        lines.push(format!(
            "Do all edits and `jj` commands inside your leased workspace path. After parking `@` on \
             `main@origin`, release it with `agy-ws release <repo> --conv {conv_id}`."
        ));
    }

    lines.join("\n")
}

/// Count compaction `"CHECKPOINT"` steps in `transcript_path` without buffering the whole file.
fn count_transcript_checkpoints(transcript_path: Option<&str>) -> usize {
    let Some(tpath) = transcript_path.filter(|s| !s.is_empty()) else {
        return 0;
    };
    let Ok(file) = File::open(tpath) else {
        return 0;
    };
    let mut count = 0;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if line.contains("\"CHECKPOINT\"")
            && let Ok(step) = serde_json::from_str::<Value>(&line)
            && step.get("type").and_then(Value::as_str) == Some("CHECKPOINT")
        {
            count += 1;
        }
    }
    count
}

fn sweep_old_markers(seen_dir: &Path) {
    let Ok(cutoff) = SystemTime::now().checked_sub(HOOK_SEEN_MAX_AGE).ok_or(()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(seen_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && modified < cutoff
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn handle_orientation(event: HookEvent, payload: &HookPayload, pool: &WorkspacePool) -> Value {
    let Some(conv_id) = payload
        .conversation_id
        .as_deref()
        .and_then(|s| ConversationId::parse(s).ok())
    else {
        return json!({});
    };
    if event == HookEvent::PreInvocation && payload.invocation_num.unwrap_or(0) != 0 {
        return json!({});
    }

    let message = build_orientation_message(&conv_id, pool);
    let checkpoint_count = count_transcript_checkpoints(payload.transcript_path.as_deref());
    let seen_dir = pool.config().state_dir().join("hook-seen");
    let seen_file = seen_dir.join(format!("{conv_id}.json"));

    if event == HookEvent::SessionStart {
        sweep_old_markers(&seen_dir);
    }

    if event == HookEvent::PreInvocation
        && let Ok(raw) = fs::read_to_string(&seen_file)
        && let Ok(prev) = serde_json::from_str::<SeenMarker>(&raw)
        && prev.message == message
        && checkpoint_count <= prev.checkpoint_count
    {
        return json!({});
    }

    if fs::create_dir_all(&seen_dir).is_ok()
        && let Ok(serialized) = serde_json::to_string(&SeenMarker {
            message: message.clone(),
            checkpoint_count,
        })
    {
        let _ = fs::write(&seen_file, serialized);
    }

    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": message
                }
            }
        ]
    })
}

fn handle_stop(payload: &HookPayload, pool: &WorkspacePool) -> Value {
    if payload.fully_idle.unwrap_or(true)
        && let Some(conv_id) = payload
            .conversation_id
            .as_deref()
            .and_then(|s| ConversationId::parse(s).ok())
    {
        let _ = pool.release_parked_for(&conv_id);
    }
    json!({})
}

/// Process one Antigravity hook JSON payload.
#[must_use]
pub fn handle_hook_payload(payload: &Value, pool: &WorkspacePool) -> HookOutput {
    let Ok(parsed) = serde_json::from_value::<HookPayload>(payload.clone()) else {
        return HookOutput::Neutral;
    };
    let event = infer_event(&parsed);
    if !is_umbrella_session(&parsed, pool) {
        return match event {
            HookEvent::PreToolUse => HookOutput::Neutral,
            _ => HookOutput::Json(json!({})),
        };
    }

    match event {
        HookEvent::PreToolUse => handle_pre_tool_use(&parsed, pool),
        HookEvent::SessionStart | HookEvent::PreInvocation => {
            HookOutput::Json(handle_orientation(event, &parsed, pool))
        }
        HookEvent::Stop => HookOutput::Json(handle_stop(&parsed, pool)),
        HookEvent::Other => HookOutput::Json(json!({})),
    }
}

/// Read an Antigravity hook payload from `reader` and write the hook response to `writer`.
///
/// Pass `&mut r` / `&mut w` when borrowing an existing reader or writer.
///
/// # Errors
/// Returns an [`io::Error`] only if writing the serialized hook response fails.
pub fn run_hook_io(
    mut reader: impl Read,
    mut writer: impl Write,
    pool: &WorkspacePool,
) -> io::Result<()> {
    let mut raw = String::new();
    if reader.read_to_string(&mut raw).is_err() || raw.trim().is_empty() {
        return Ok(());
    }
    let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    if !payload.is_object() {
        return Ok(());
    }
    if let HookOutput::Json(value) = handle_hook_payload(&payload, pool) {
        writeln!(writer, "{value}")?;
    }
    Ok(())
}
