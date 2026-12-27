//! Integration tests for `agy-ws` workspace pooling and Antigravity hooks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::json;
use tempfile::TempDir;

use agy_ws::hook::{HookOutput, handle_hook_payload, run_hook_io};
use agy_ws::pool::{
    ConversationId, Lease, PoolConfig, PoolError, ReleaseMode, RepoName, WorkspacePool,
};

struct TestFixture {
    _tmp: TempDir,
    home: PathBuf,
    root: PathBuf,
    repo_dir: PathBuf,
    plain_dir: PathBuf,
    pool: WorkspacePool,
}

impl TestFixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let base = fs::canonicalize(tmp.path()).expect("canonicalize tempdir");
        let home = base.join("home");
        let root = home.join("workspace");
        let state = base.join("state");
        let brain = base.join("brain");
        let repo_dir = root.join("nix-config");
        let plain_dir = root.join("esphome-configs");

        fs::create_dir_all(&repo_dir).expect("create repo_dir");
        fs::create_dir_all(&plain_dir).expect("create plain_dir");

        run_jj(&["git", "init", "--colocate"], &repo_dir, &home);
        run_jj(
            &["config", "set", "--repo", "user.name", "Test User"],
            &repo_dir,
            &home,
        );
        run_jj(
            &["config", "set", "--repo", "user.email", "test@example.com"],
            &repo_dir,
            &home,
        );
        fs::write(repo_dir.join("README.md"), "hello\n").expect("write README");
        run_jj(&["commit", "-m", "initial"], &repo_dir, &home);

        fs::write(plain_dir.join("sensor.yaml"), "esphome:\n").expect("write sensor.yaml");

        let config = PoolConfig::new(&root, &state, &brain, Duration::from_mins(1));
        Self {
            _tmp: tmp,
            home,
            root,
            repo_dir,
            plain_dir,
            pool: WorkspacePool::new(config),
        }
    }
}

fn repo(name: &str) -> RepoName {
    RepoName::parse(name).expect("valid repo name")
}

fn conv(id: &str) -> ConversationId {
    ConversationId::parse(id).expect("valid conversation id")
}

fn at(secs: u64) -> std::time::SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn run_jj(args: &[&str], cwd: &Path, home: &Path) {
    let out = Command::new("jj")
        .arg("--no-pager")
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .output()
        .expect("run jj");
    assert!(
        out.status.success(),
        "jj {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn newtype_validation_rejects_traversal_and_invalid_chars() {
    for bad in [
        "",
        "   ",
        ".",
        "..",
        ".hidden",
        "a/b",
        "a\\b",
        "../etc/passwd",
        "bad\nid",
        "émoji",
    ] {
        assert!(
            ConversationId::parse(bad).is_err(),
            "expected ConversationId::parse({bad:?}) to fail"
        );
    }
    for bad in ["", ".", "..", ".worktrees", "a/b", "a\\b", "bad\0name"] {
        assert!(
            RepoName::parse(bad).is_err(),
            "expected RepoName::parse({bad:?}) to fail"
        );
    }

    // Corrupt lease JSON with traversal conversation_id is rejected on deserialization.
    let bad_json = json!({
        "repo": "nix-config",
        "slot": 1,
        "workspace_name": "agy-nix-config-1",
        "path": "/tmp/slot-1",
        "conversation_id": "../../etc/passwd",
        "claimed_at": 1_700_000_000
    });
    assert!(serde_json::from_value::<Lease>(bad_json).is_err());

    // Legacy floating-point `claimed_at` deserializes cleanly.
    let legacy_json = json!({
        "repo": "nix-config",
        "slot": 1,
        "workspace_name": "agy-nix-config-1",
        "path": "/tmp/slot-1",
        "conversation_id": "conv-1",
        "claimed_at": 1_700_000_000.75
    });
    let parsed: Lease = serde_json::from_value(legacy_json).expect("legacy float timestamp");
    assert_eq!(parsed.claimed_at, 1_700_000_000);
}

#[test]
fn discover_canonical_repos_ignores_secondary_and_non_jj() {
    let fx = TestFixture::new();
    let secondary = fx.root.join("nix-config-b");
    run_jj(
        &[
            "workspace",
            "add",
            secondary.to_str().unwrap(),
            "--name",
            "nix-config-b",
            "-r",
            "@-",
        ],
        &fx.repo_dir,
        &fx.home,
    );
    assert_eq!(fx.pool.discover_repos(), vec![repo("nix-config")]);
}

#[test]
fn claim_idempotent_concurrent_and_reuse() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let now = 1_700_000_000;

    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    assert_eq!(l1.slot.get(), 1);
    assert!(l1.path.is_dir());

    let l1_again = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now + 5))
        .expect("re-claim 1");
    assert_eq!(l1_again.slot.get(), 1);
    assert_eq!(l1_again.path, l1.path);

    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 10))
        .expect("claim 2");
    assert_eq!(l2.slot.get(), 2);
    assert_ne!(l2.path, l1.path);

    assert!(
        fx.pool
            .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
            .expect("release")
    );
    let l3 = fx
        .pool
        .claim_at(&r, &conv("conv-3"), at(now + 20))
        .expect("claim 3");
    assert_eq!(l3.slot.get(), 1);
}

#[test]
fn parallel_claims_assign_distinct_slots_under_flock() {
    let fx = TestFixture::new();
    let pool_a = fx.pool.clone();
    let pool_b = fx.pool;

    let t1 = thread::spawn(move || pool_a.claim(&repo("nix-config"), &conv("parallel-1")));
    let t2 = thread::spawn(move || pool_b.claim(&repo("nix-config"), &conv("parallel-2")));

    let l1 = t1.join().expect("t1 join").expect("claim 1");
    let l2 = t2.join().expect("t2 join").expect("claim 2");
    assert_ne!(l1.slot, l2.slot);
    assert_ne!(l1.path, l2.path);
}

#[test]
fn dirty_slot_is_never_reclaimed_or_released_without_force() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let now = 1_700_000_000;

    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    fs::write(l1.path.join("README.md"), "wip edit\n").expect("dirty write");

    let err = fx
        .pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect_err("dirty release must fail");
    assert!(matches!(err, PoolError::DirtyWorkspace { .. }));

    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 10_000))
        .expect("claim 2");
    assert_eq!(l2.slot.get(), 2);

    // Explicit Force release succeeds even when dirty.
    assert!(
        fx.pool
            .release(&r, &conv("conv-1"), ReleaseMode::Force)
            .expect("force release")
    );
}

#[test]
fn orphan_lease_for_deleted_slot_is_garbage_collected() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let now = 1_700_000_000;

    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    run_jj(
        &["workspace", "forget", &l1.workspace_name],
        &fx.repo_dir,
        &fx.home,
    );
    fs::remove_dir_all(&l1.path).expect("delete slot-1 dir");

    // Next claim should GC the orphan lease and reallocate slot-1 cleanly.
    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 5))
        .expect("claim 2");
    assert_eq!(l2.slot.get(), 1);
    assert!(l2.path.is_dir());
}

#[test]
fn stale_clean_slot_is_reclaimed() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let now = 1_700_000_000;

    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    assert_eq!(l1.slot.get(), 1);

    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 120))
        .expect("claim 2");
    assert_eq!(l2.slot.get(), 1);
    assert_eq!(l2.conversation_id, conv("conv-2"));
}

#[test]
fn prune_keeps_warm_clean_slots_and_protects_leased() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let now = 1_700_000_000;

    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now))
        .expect("claim 2");
    let l3 = fx
        .pool
        .claim_at(&r, &conv("conv-3"), at(now))
        .expect("claim 3");
    fx.pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect("rel 1");
    fx.pool
        .release(&r, &conv("conv-2"), ReleaseMode::IfClean)
        .expect("rel 2");
    fx.pool
        .release(&r, &conv("conv-3"), ReleaseMode::IfClean)
        .expect("rel 3");

    let removed = fx.pool.prune_at(Some(&r), 2, at(now + 5)).expect("prune");
    assert_eq!(removed, vec![l3.path.clone()]);
    assert!(l1.path.is_dir());
    assert!(l2.path.is_dir());
    assert!(!l3.path.exists());

    let status = fx.pool.status_at(at(now + 5));
    assert_eq!(status.repos[&r].slots.len(), 2);
}

#[test]
fn hooks_out_of_scope_and_legacy_projects_are_neutral() {
    let fx = TestFixture::new();
    let ha_ws = fx.home.join("ha-monitor/workspace");
    let pre_tool = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-ha",
        "cwd": ha_ws,
        "workspacePaths": [ha_ws],
        "toolCall": {
            "name": "write_file",
            "args": { "Path": fx.repo_dir.join("README.md") }
        }
    });
    assert_eq!(
        handle_hook_payload(&pre_tool, &fx.pool),
        HookOutput::Neutral
    );

    let sess = json!({
        "hookEventName": "SessionStart",
        "conversationId": "conv-ha",
        "cwd": ha_ws,
        "workspacePaths": [ha_ws]
    });
    assert_eq!(
        handle_hook_payload(&sess, &fx.pool),
        HookOutput::Json(json!({}))
    );

    // Legacy dedicated jj project inside the workspace root is also untouched.
    let legacy_pre = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-legacy",
        "cwd": fx.repo_dir,
        "workspacePaths": [fx.repo_dir],
        "toolCall": {
            "name": "write_file",
            "args": { "Path": fx.repo_dir.join("README.md") }
        }
    });
    assert_eq!(
        handle_hook_payload(&legacy_pre, &fx.pool),
        HookOutput::Neutral
    );
}

#[test]
fn hooks_session_start_and_compaction_re_injection() {
    let fx = TestFixture::new();
    let transcript = fx.home.join("transcript.jsonl");
    fs::write(&transcript, "{\"type\":\"USER_MESSAGE\"}\n").expect("write transcript");

    let out = handle_hook_payload(
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": "conv-a",
            "cwd": fx.root,
            "workspacePaths": [fx.root],
            "transcriptPath": transcript
        }),
        &fx.pool,
    );
    let HookOutput::Json(parsed) = out else {
        panic!("expected Json from SessionStart");
    };
    let msg = parsed["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("systemMessage text");
    assert!(msg.contains("agy-ws claim"));

    // Subsequent PreInvocation without compaction or lease change emits empty {}.
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "conv-a",
                "invocationNum": 0,
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "transcriptPath": transcript
            }),
            &fx.pool,
        ),
        HookOutput::Json(json!({}))
    );

    // Appending a CHECKPOINT causes exactly ONE re-injection; later messages do NOT re-spam.
    fs::write(
        &transcript,
        "{\"type\":\"USER_MESSAGE\"}\n{\"type\":\"CHECKPOINT\"}\n",
    )
    .expect("append checkpoint");
    let HookOutput::Json(re_injected) = handle_hook_payload(
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "conv-a",
            "invocationNum": 0,
            "cwd": fx.root,
            "workspacePaths": [fx.root],
            "transcriptPath": transcript
        }),
        &fx.pool,
    ) else {
        panic!("expected re-injection after compaction");
    };
    assert!(re_injected.get("injectSteps").is_some());

    fs::write(
        &transcript,
        "{\"type\":\"USER_MESSAGE\"}\n{\"type\":\"CHECKPOINT\"}\n{\"type\":\"USER_MESSAGE\"}\n",
    )
    .expect("append normal message");
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "conv-a",
                "invocationNum": 0,
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "transcriptPath": transcript
            }),
            &fx.pool,
        ),
        HookOutput::Json(json!({}))
    );
}

#[test]
fn hooks_file_tool_guards() {
    let fx = TestFixture::new();

    // File edit guards: canonical denied, non-jj allowed, own slot allowed, other slot denied.
    let deny_canonical = handle_hook_payload(
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-a",
            "cwd": fx.root,
            "workspacePaths": [fx.root],
            "toolCall": {
                "name": "edit_file",
                "args": { "Path": fx.repo_dir.join("README.md") }
            }
        }),
        &fx.pool,
    );
    assert!(matches!(deny_canonical, HookOutput::Json(v) if v["decision"] == "deny"));

    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "toolCall": {
                    "name": "edit_file",
                    "args": { "Path": fx.plain_dir.join("sensor.yaml") }
                }
            }),
            &fx.pool,
        ),
        HookOutput::Neutral
    );

    let lease_a = fx
        .pool
        .claim(&repo("nix-config"), &conv("conv-a"))
        .expect("claim a");
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "toolCall": {
                    "name": "write_file",
                    "args": { "Path": lease_a.path.join("README.md") }
                }
            }),
            &fx.pool,
        ),
        HookOutput::Neutral
    );

    let deny_other = handle_hook_payload(
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-b",
            "cwd": fx.root,
            "workspacePaths": [fx.root],
            "toolCall": {
                "name": "write_file",
                "args": { "Path": lease_a.path.join("README.md") }
            }
        }),
        &fx.pool,
    );
    assert!(matches!(deny_other, HookOutput::Json(v) if v["decision"] == "deny"));
}

#[test]
fn hooks_shell_bypass_guards_and_stop_auto_release() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let lease_a = fx.pool.claim(&r, &conv("conv-a")).expect("claim a");

    // Adversarial shell bypass attempts in canonical repo must all be denied.
    let bypasses = [
        format!("cd {} && jj --no-pager new", fx.repo_dir.display()),
        format!("(cd {} && jj new)", fx.repo_dir.display()),
        format!("echo ok | jj -R {} new", fx.repo_dir.display()),
        format!("timeout 10 jj -R {} commit -m x", fx.repo_dir.display()),
        format!("bash -c 'cd {} && jj new'", fx.repo_dir.display()),
        format!("git --git-dir={}/.git commit -m x", fx.repo_dir.display()),
        format!("env -C {} jj new", fx.repo_dir.display()),
        format!("cd {} && jj new &", fx.repo_dir.display()),
    ];
    for cmd in &bypasses {
        let out = handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "toolCall": { "name": "run_command", "args": { "CommandLine": cmd } }
            }),
            &fx.pool,
        );
        assert!(
            matches!(out, HookOutput::Json(ref v) if v["decision"] == "deny"),
            "expected deny for command: {cmd}, got {out:?}"
        );
    }

    // Read-only commands in canonical repo remain allowed (neutral).
    for cmd in [
        format!("cd {} && jj --no-pager st", fx.repo_dir.display()),
        format!(
            "cd {} && jj --no-pager log -n 5 | head -n 5",
            fx.repo_dir.display()
        ),
        "agy-ws claim nix-config --conv conv-a".to_owned(),
    ] {
        let out = handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "toolCall": { "name": "run_command", "args": { "CommandLine": cmd } }
            }),
            &fx.pool,
        );
        assert_eq!(out, HookOutput::Neutral, "expected Neutral for {cmd}");
    }

    // run_hook_io writes nothing on Neutral PreToolUse and valid JSON on Deny.
    let mut neutral_out = Vec::new();
    let neutral_in = serde_json::to_vec(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-a",
        "cwd": fx.root,
        "workspacePaths": [fx.root],
        "toolCall": { "name": "run_command", "args": { "CommandLine": "ls" } }
    }))
    .unwrap();
    run_hook_io(neutral_in.as_slice(), &mut neutral_out, &fx.pool).expect("hook io");
    assert_eq!(neutral_out, b"");

    // Dirty slot -> Stop preserves lease.
    fs::write(lease_a.path.join("README.md"), "dirty\n").expect("dirty write");
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-a",
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "fullyIdle": true
            }),
            &fx.pool,
        ),
        HookOutput::Json(json!({}))
    );
    assert_eq!(
        fx.pool.status().repos[&r].slots[0].conversation_id,
        Some(conv("conv-a"))
    );

    // Park @ cleanly on root() -> Stop auto-releases lease.
    run_jj(&["new", "root()"], &lease_a.path, &fx.home);
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-a",
                "cwd": fx.root,
                "workspacePaths": [fx.root],
                "fullyIdle": true
            }),
            &fx.pool,
        ),
        HookOutput::Json(json!({}))
    );
    assert_eq!(fx.pool.status().repos[&r].slots[0].conversation_id, None);
}
