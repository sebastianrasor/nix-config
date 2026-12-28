//! Antigravity lifecycle hook handler for pooled Jujutsu workspaces.

mod shell;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use fs_err::{self as fs, File};
use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::pool::{
    ConversationId, RepoName, WorkspacePool, atomic_write_json, compact_workspace_status,
    dir_entries, home_dir, is_canonical_jj_repo, normalize_path, parse_slot_dir_name,
    resolve_path_from,
};

/// Maximum age of cached per-conversation orientation markers before sweeping (7 days).
const HOOK_SEEN_MAX_AGE: Duration = Duration::from_hours(7 * 24);

/// Typed output produced by [`handle_hook_payload`].
///
/// Antigravity treats `{}` on `PreToolUse` as a deny with no reason; a neutral
/// pass-through MUST emit empty stdout ([`HookOutput::Neutral`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutput {
    Neutral,
    Empty,
    Deny { reason: String },
    InjectSystemMessage(String),
}

impl HookOutput {
    /// Serialize this hook response in Antigravity's wire format.
    ///
    /// # Errors
    /// Returns an [`io::Error`] if writing or serializing to `writer` fails.
    pub fn write_json(&self, writer: &mut impl Write) -> io::Result<()> {
        let body = match self {
            Self::Neutral => return Ok(()),
            Self::Empty => return writer.write_all(b"{}\n"),
            Self::Deny { reason } => json!({ "decision": "deny", "reason": reason }),
            Self::InjectSystemMessage(msg) => {
                json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] })
            }
        };
        serde_json::to_writer(&mut *writer, &body)?;
        writer.write_all(b"\n")
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookPayload {
    #[serde(
        default,
        alias = "hook_event_name",
        deserialize_with = "deserialize_opt_hook_event"
    )]
    hook_event_name: Option<HookEvent>,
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

impl HookPayload {
    fn conversation_id(&self) -> Option<ConversationId> {
        self.conversation_id
            .as_deref()
            .and_then(|s| ConversationId::try_new(s).ok())
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum HookEvent {
    SessionStart,
    PreInvocation,
    PreToolUse,
    Stop,
    #[serde(other)]
    Other,
}

fn deserialize_opt_hook_event<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<HookEvent>, D::Error> {
    let Some(s) = Option::<String>::deserialize(d)?.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    HookEvent::deserialize(s.into_deserializer()).map(Some)
}

#[derive(Debug, Serialize, Deserialize)]
struct SeenMarker {
    message: String,
    checkpoint_count: usize,
}

#[derive(Debug, Deserialize)]
struct TranscriptStep<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
}

enum TargetClass {
    Canonical { repo: RepoName },
    Slot { repo: RepoName, slot: NonZeroU32 },
}

impl TargetClass {
    const fn repo(&self) -> &RepoName {
        match self {
            Self::Canonical { repo } | Self::Slot { repo, .. } => repo,
        }
    }
}

const fn infer_event(payload: &HookPayload) -> HookEvent {
    if let Some(event) = payload.hook_event_name {
        event
    } else if payload.tool_call.is_some() {
        HookEvent::PreToolUse
    } else if payload.fully_idle.is_some() || payload.termination_reason.is_some() {
        HookEvent::Stop
    } else if payload.invocation_num.is_some() {
        HookEvent::PreInvocation
    } else {
        HookEvent::SessionStart
    }
}

fn inside_jj_workspace(path: &Path, stop_at: &Path) -> bool {
    let mut cur = normalize_path(path);
    loop {
        if cur.join(".jj").exists() {
            return true;
        }
        if cur == stop_at || !cur.pop() {
            return false;
        }
    }
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

fn is_umbrella_session(payload: &HookPayload, pool: &WorkspacePool) -> bool {
    let root = pool.config().root();
    if root.join(".jj").exists() {
        return false;
    }
    let ws_paths: Vec<PathBuf> = payload
        .workspace_paths
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| normalize_path(Path::new(s)))
        .collect();
    let has_root = ws_paths.iter().any(|p| p == root);

    if let Some(cwd_str) = non_empty(payload.cwd.as_deref()) {
        let cwd = normalize_path(Path::new(cwd_str));
        return cwd == root || (has_root && !inside_jj_workspace(&cwd, root));
    }
    has_root && ws_paths.iter().all(|p| !inside_jj_workspace(p, root))
}

fn classify_target_path(path: &Path, pool: &WorkspacePool) -> Option<TargetClass> {
    let resolved = normalize_path(path);
    let worktrees_dir = normalize_path(&pool.config().worktrees_dir());
    if let Ok(rel) = resolved.strip_prefix(&worktrees_dir) {
        let mut comps = rel.components();
        let repo = RepoName::try_new(comps.next()?.as_os_str().to_str()?).ok()?;
        let slot = parse_slot_dir_name(comps.next()?.as_os_str().to_str()?)?;
        return Some(TargetClass::Slot { repo, slot });
    }
    let root = pool.config().root();
    if let Ok(rel) = resolved.strip_prefix(root) {
        let repo = RepoName::try_new(rel.components().next()?.as_os_str().to_str()?).ok()?;
        if is_canonical_jj_repo(&root.join(&repo)) {
            return Some(TargetClass::Canonical { repo });
        }
    }
    None
}

fn check_path_access(
    target: &Path,
    conv_id: &ConversationId,
    pool: &WorkspacePool,
) -> Option<String> {
    let class = classify_target_path(target, pool)?;
    let repo = class.repo();
    let leases = pool.leases(Some(repo));
    let owned = leases.iter().find(|l| &l.conversation_id == conv_id);
    let guidance = owned.map_or_else(
        || {
            format!(
                "Claim an isolated workspace first: agy-ws claim {repo} (defaults to $ANTIGRAVITY_CONVERSATION_ID; or pass --conv {conv_id})"
            )
        },
        |l| {
            format!(
                "Use your already-leased workspace for {repo}: {}",
                l.path.display()
            )
        },
    );
    match class {
        TargetClass::Canonical { .. } => Some(format!(
            "Do not modify the shared canonical jj repo {} directly (multiple concurrent sessions share it). {guidance}",
            pool.config().repo_dir(repo).display()
        )),
        TargetClass::Slot { slot, .. } => {
            let holder = leases
                .iter()
                .find(|l| l.slot == slot)
                .map(|l| &l.conversation_id);
            if holder == Some(conv_id) {
                return None;
            }
            Some(holder.map_or_else(
                || format!("Pool slot {repo}/slot-{slot} is not leased to this conversation. {guidance}"),
                |h| format!("Pool slot {repo}/slot-{slot} is currently leased by another conversation ({}). {guidance}", h.short()),
            ))
        }
    }
}

fn handle_pre_tool_use(payload: &HookPayload, pool: &WorkspacePool) -> HookOutput {
    let (Some(tc), Some(conv_id)) = (&payload.tool_call, payload.conversation_id()) else {
        return HookOutput::Neutral;
    };
    let Some(name) = tc.name.as_deref() else {
        return HookOutput::Neutral;
    };
    let home = home_dir();
    let base_cwd = non_empty(payload.cwd.as_deref()).map_or_else(
        || pool.config().root().to_path_buf(),
        |s| normalize_path(Path::new(s)),
    );

    let reason = match name {
        "write_file"
        | "edit_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => non_empty(tc.args.path.as_deref()).and_then(|raw| {
            check_path_access(&resolve_path_from(raw, &base_cwd, &home), &conv_id, pool)
        }),
        "run_command" => tc
            .args
            .command_line
            .as_deref()
            .filter(|cmd| !cmd.trim().is_empty())
            .and_then(|cmd| {
                let start_dir = non_empty(tc.args.cwd.as_deref())
                    .map_or(base_cwd, |s| normalize_path(Path::new(s)));
                shell::check_shell_command(cmd, &start_dir, &home, &|t| {
                    check_path_access(t, &conv_id, pool)
                })
            }),
        _ => None,
    };
    reason.map_or(HookOutput::Neutral, |reason| HookOutput::Deny { reason })
}

fn build_orientation_message(conv_id: &ConversationId, pool: &WorkspacePool) -> String {
    let leases = pool.leases_for(conv_id);
    if leases.is_empty() {
        let repos = pool.discover_repos();
        let hint = if repos.is_empty() {
            "jj repos".to_owned()
        } else {
            repos
                .iter()
                .map(RepoName::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        return format!(
            "Workspace pool active (conversation {conv_id}; canonical jj repos: {hint}). \
             Read files in {}/<repo> freely, but never edit or run mutating `jj` commands in the \
             canonical checkout. Before editing a jj repo, claim an isolated workspace with \
             `agy-ws claim <repo>` (defaults to `$ANTIGRAVITY_CONVERSATION_ID`; `--conv {conv_id}` \
             remains accepted) and work inside the returned path; after parking `@` on \
             `main@origin`, release it with `agy-ws release <repo>`.",
            pool.config().root().display()
        );
    }
    let mut lines = vec![format!(
        "Leased jj workspace(s) for conversation {conv_id}:"
    )];
    for l in &leases {
        let suffix =
            compact_workspace_status(&l.path).map_or_else(String::new, |s| format!(" [{s}]"));
        lines.push(format!(
            "- {}: {} ({}){suffix}",
            l.repo,
            l.path.display(),
            l.workspace_name
        ));
    }
    lines.push(format!(
        "Do all edits and `jj` commands inside your leased workspace path. After parking `@` on \
         `main@origin`, release it with `agy-ws release <repo>` (defaults to \
         `$ANTIGRAVITY_CONVERSATION_ID`; `--conv {conv_id}` remains accepted)."
    ));
    lines.join("\n")
}

/// Count compaction `"CHECKPOINT"` steps in `transcript_path` reusing a single line buffer.
fn count_transcript_checkpoints(transcript_path: Option<&str>) -> usize {
    let Some(file) = non_empty(transcript_path).and_then(|p| File::open(p).ok()) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut count = 0;
    while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
        if line.contains("\"CHECKPOINT\"")
            && serde_json::from_str::<TranscriptStep<'_>>(&line)
                .is_ok_and(|s| s.kind == Some("CHECKPOINT"))
        {
            count += 1;
        }
        line.clear();
    }
    count
}

fn sweep_old_markers(seen_dir: &Path) {
    let Some(cutoff) = SystemTime::now().checked_sub(HOOK_SEEN_MAX_AGE) else {
        return;
    };
    for entry in dir_entries(seen_dir) {
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn handle_orientation(event: HookEvent, payload: &HookPayload, pool: &WorkspacePool) -> HookOutput {
    let Some(conv_id) = payload.conversation_id() else {
        return HookOutput::Empty;
    };
    if event == HookEvent::PreInvocation && payload.invocation_num.unwrap_or(0) != 0 {
        return HookOutput::Empty;
    }
    let message = build_orientation_message(&conv_id, pool);
    let checkpoint_count = count_transcript_checkpoints(payload.transcript_path.as_deref());
    let seen_dir = pool.config().seen_dir();
    let seen_file = seen_dir.join(format!("{conv_id}.json"));

    if event == HookEvent::SessionStart {
        sweep_old_markers(&seen_dir);
    } else if fs::read_to_string(&seen_file)
        .ok()
        .and_then(|raw| serde_json::from_str::<SeenMarker>(&raw).ok())
        .is_some_and(|prev| prev.message == message && checkpoint_count <= prev.checkpoint_count)
    {
        return HookOutput::Empty;
    }

    let _ = atomic_write_json(
        &seen_file,
        &SeenMarker {
            message: message.clone(),
            checkpoint_count,
        },
    );
    HookOutput::InjectSystemMessage(message)
}

fn handle_parsed_payload(payload: &HookPayload, pool: &WorkspacePool) -> HookOutput {
    let event = infer_event(payload);
    if !is_umbrella_session(payload, pool) {
        return if event == HookEvent::PreToolUse {
            HookOutput::Neutral
        } else {
            HookOutput::Empty
        };
    }
    match event {
        HookEvent::PreToolUse => handle_pre_tool_use(payload, pool),
        HookEvent::SessionStart | HookEvent::PreInvocation => {
            handle_orientation(event, payload, pool)
        }
        HookEvent::Stop => {
            if payload.fully_idle.unwrap_or(true)
                && let Some(conv_id) = payload.conversation_id()
            {
                let _ = pool.release_parked_for(&conv_id);
            }
            HookOutput::Empty
        }
        HookEvent::Other => HookOutput::Empty,
    }
}

/// Process one Antigravity hook JSON payload without cloning it.
#[must_use]
pub fn handle_hook_payload(payload: &Value, pool: &WorkspacePool) -> HookOutput {
    HookPayload::deserialize(payload).map_or(HookOutput::Neutral, |parsed| {
        handle_parsed_payload(&parsed, pool)
    })
}

/// Read an Antigravity hook payload from `reader` and write the response to `writer`.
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
    let Ok(payload) = serde_json::from_str::<HookPayload>(&raw) else {
        return Ok(());
    };
    handle_parsed_payload(&payload, pool).write_json(&mut writer)
}
