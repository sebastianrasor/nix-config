//! Integration tests for `agy-ws` workspace pooling and Antigravity hooks.

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tempfile::TempDir;

use agy_ws::hook::{HookOutput, handle_hook_payload, run_hook_io};
use agy_ws::pool::{
    CanonicalSync, ConversationId, FetchOutcome, FetchPolicy, Lease, PoolConfig, PoolError,
    ReleaseMode, RepoName, WorkspacePool,
};

struct TestFixture {
    _tmp: TempDir,
    base: PathBuf,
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
        let (home, root) = (base.join("home"), base.join("home/workspace"));
        let (repo_dir, plain_dir) = (root.join("nix-config"), root.join("esphome-configs"));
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

        let config = PoolConfig::default()
            .with_root(&root)
            .with_state_dir(base.join("state"))
            .with_brain_dir(base.join("brain"))
            .with_stale_timeout(Duration::from_mins(1));
        Self {
            _tmp: tmp,
            base,
            home,
            root,
            repo_dir,
            plain_dir,
            pool: WorkspacePool::new(config),
        }
    }

    /// Create a bare `origin` remote seeded with `initial`, then push a `second` commit from a clone.
    fn setup_origin_with_second_commit(&self) {
        let origin = self.base.join("origin.git");
        let other = self.base.join("other");
        let git_out = Command::new("git")
            .args(["init", "--bare"])
            .arg(&origin)
            .env("HOME", &self.home)
            .output()
            .expect("git init --bare");
        assert!(
            git_out.status.success(),
            "git init --bare failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let origin_str = origin.to_str().expect("utf8 origin path");
        run_jj(
            &["git", "remote", "add", "origin", origin_str],
            &self.repo_dir,
            &self.home,
        );
        run_jj(
            &["bookmark", "create", "main", "-r", "@-"],
            &self.repo_dir,
            &self.home,
        );
        run_jj(
            &["git", "push", "--remote", "origin", "--bookmark", "main"],
            &self.repo_dir,
            &self.home,
        );

        let other_str = other.to_str().expect("utf8 other path");
        run_jj(
            &["git", "clone", "--colocate", origin_str, other_str],
            &self.base,
            &self.home,
        );
        run_jj(
            &["config", "set", "--repo", "user.name", "Other User"],
            &other,
            &self.home,
        );
        run_jj(
            &["config", "set", "--repo", "user.email", "other@example.com"],
            &other,
            &self.home,
        );
        run_jj(&["bookmark", "track", "main@origin"], &other, &self.home);
        run_jj(&["new", "main"], &other, &self.home);
        fs::write(other.join("SECOND.md"), "second\n").expect("write SECOND.md");
        run_jj(&["commit", "-m", "second"], &other, &self.home);
        run_jj(&["bookmark", "set", "main", "-r", "@-"], &other, &self.home);
        run_jj(
            &["git", "push", "--remote", "origin", "--bookmark", "main"],
            &other,
            &self.home,
        );
    }

    fn run_cli(&self, args: &[&str], conv_env: Option<&str>) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-ws"));
        cmd.arg("--root")
            .arg(&self.root)
            .arg("--state-dir")
            .arg(self.base.join("state"))
            .arg("--brain-dir")
            .arg(self.base.join("brain"))
            .args(args)
            .env("HOME", &self.home);
        match conv_env {
            Some(v) => {
                cmd.env("ANTIGRAVITY_CONVERSATION_ID", v);
            }
            None => {
                cmd.env_remove("ANTIGRAVITY_CONVERSATION_ID");
            }
        }
        cmd.output().expect("run agy-ws")
    }

    fn hook(&self, payload: &Value) -> HookOutput {
        handle_hook_payload(payload, &self.pool)
    }

    fn pre_tool(&self, conv: &str, name: &str, args: &Value) -> HookOutput {
        self.hook(&json!({
            "hookEventName": "PreToolUse",
            "conversationId": conv,
            "cwd": self.root,
            "workspacePaths": [self.root],
            "toolCall": { "name": name, "args": args },
        }))
    }

    fn hook_io(&self, payload: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        let bytes = serde_json::to_vec(payload).expect("serialize payload");
        run_hook_io(bytes.as_slice(), &mut out, &self.pool).expect("hook io");
        out
    }
}

fn repo(name: &str) -> RepoName {
    RepoName::try_new(name).expect("valid repo name")
}

fn conv(id: &str) -> ConversationId {
    ConversationId::try_new(id).expect("valid conversation id")
}

fn at(secs: u64) -> SystemTime {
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
        "jj {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn parent_commit_desc(dir: &Path, home: &Path) -> String {
    let out = Command::new("jj")
        .args([
            "--no-pager",
            "--ignore-working-copy",
            "log",
            "-r",
            "@-",
            "--no-graph",
            "-T",
            "description.first_line()",
        ])
        .current_dir(dir)
        .env("HOME", home)
        .output()
        .expect("run jj log");
    assert!(
        out.status.success(),
        "jj log failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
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
        "a b",
        "a;b",
        "$HOME",
    ] {
        assert!(
            ConversationId::try_new(bad).is_err(),
            "ConversationId({bad:?})"
        );
        assert!(RepoName::try_new(bad).is_err(), "RepoName({bad:?})");
    }
    let bad_json = json!({
        "repo": "nix-config", "slot": 1, "workspace_name": "agy-nix-config-1",
        "path": "/tmp/slot-1", "conversation_id": "../../etc/passwd", "claimed_at": 1_700_000_000,
    });
    assert!(serde_json::from_value::<Lease>(bad_json).is_err());

    let legacy_json = json!({
        "repo": "nix-config", "slot": 1, "workspace_name": "agy-nix-config-1",
        "path": "/tmp/slot-1", "conversation_id": "conv-1", "claimed_at": 1_700_000_000.75,
    });
    assert_eq!(
        serde_json::from_value::<Lease>(legacy_json)
            .unwrap()
            .claimed_at,
        1_700_000_000
    );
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
    let (r, now) = (repo("nix-config"), 1_700_000_000);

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
    assert_eq!((l1_again.slot.get(), l1_again.path), (1, l1.path.clone()));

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
    assert_eq!(
        fx.pool
            .claim_at(&r, &conv("conv-3"), at(now + 20))
            .unwrap()
            .slot
            .get(),
        1
    );
}

#[test]
fn parallel_claims_assign_distinct_slots_under_flock() {
    let fx = TestFixture::new();
    let (pool_a, pool_b) = (fx.pool.clone(), fx.pool);
    let t1 = thread::spawn(move || pool_a.claim(&repo("nix-config"), &conv("parallel-1")));
    let t2 = thread::spawn(move || pool_b.claim(&repo("nix-config"), &conv("parallel-2")));
    let (l1, l2) = (t1.join().unwrap().unwrap(), t2.join().unwrap().unwrap());
    assert_ne!(l1.slot, l2.slot);
    assert_ne!(l1.path, l2.path);
}

#[test]
fn dirty_slot_is_never_reclaimed_or_released_without_force() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    fs::write(l1.path.join("README.md"), "wip edit\n").expect("dirty write");

    let err = fx
        .pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect_err("dirty");
    assert!(matches!(err, PoolError::DirtyWorkspace { .. }));
    assert_eq!(
        fx.pool
            .claim_at(&r, &conv("conv-2"), at(now + 10_000))
            .unwrap()
            .slot
            .get(),
        2
    );
    assert!(
        fx.pool
            .release(&r, &conv("conv-1"), ReleaseMode::Force)
            .expect("force release")
    );
}

#[test]
fn orphan_lease_for_deleted_slot_is_garbage_collected() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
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
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    assert_eq!(
        fx.pool
            .claim_at(&r, &conv("conv-1"), at(now))
            .unwrap()
            .slot
            .get(),
        1
    );
    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 120))
        .expect("claim 2");
    assert_eq!((l2.slot.get(), l2.conversation_id), (1, conv("conv-2")));
}

#[test]
fn prune_keeps_warm_clean_slots_and_protects_leased() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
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
    for id in ["conv-1", "conv-2", "conv-3"] {
        fx.pool
            .release(&r, &conv(id), ReleaseMode::IfClean)
            .expect("release");
    }
    assert_eq!(
        fx.pool.prune_at(Some(&r), 2, at(now + 5)).unwrap(),
        vec![l3.path.clone()]
    );
    assert!(l1.path.is_dir() && l2.path.is_dir() && !l3.path.exists());
    // Verify `Borrow<str>` lookup works on `BTreeMap<RepoName, _>`.
    assert_eq!(
        fx.pool
            .status_at(at(now + 5))
            .repos
            .get("nix-config")
            .unwrap()
            .slots
            .len(),
        2
    );
}

#[test]
fn hooks_out_of_scope_and_legacy_projects_are_neutral() {
    let fx = TestFixture::new();
    let ha_ws = fx.home.join("ha-monitor/workspace");
    assert_eq!(
        fx.hook(&json!({
            "hookEventName": "PreToolUse", "conversationId": "conv-ha",
            "cwd": ha_ws, "workspacePaths": [ha_ws],
            "toolCall": { "name": "write_file", "args": { "Path": fx.repo_dir.join("README.md") } }
        })),
        HookOutput::Neutral
    );
    assert_eq!(
        fx.hook(&json!({
            "hookEventName": "SessionStart", "conversationId": "conv-ha",
            "cwd": ha_ws, "workspacePaths": [ha_ws],
        })),
        HookOutput::Empty
    );
    assert_eq!(
        fx.hook(&json!({
            "hookEventName": "PreToolUse", "conversationId": "conv-legacy",
            "cwd": fx.repo_dir, "workspacePaths": [fx.repo_dir],
            "toolCall": { "name": "write_file", "args": { "Path": fx.repo_dir.join("README.md") } }
        })),
        HookOutput::Neutral
    );
}

#[test]
fn hooks_session_start_and_compaction_re_injection() {
    let fx = TestFixture::new();
    let transcript = fx.home.join("transcript.jsonl");
    let event = |name: &str, id: &str| {
        json!({
            "hookEventName": name, "conversationId": id, "invocationNum": 0,
            "cwd": fx.root, "workspacePaths": [fx.root], "transcriptPath": transcript,
        })
    };
    fs::write(&transcript, "{\"type\":\"USER_MESSAGE\"}\n").expect("write transcript");

    let HookOutput::InjectSystemMessage(msg) = fx.hook(&event("SessionStart", "conv-a")) else {
        panic!("expected InjectSystemMessage from SessionStart");
    };
    assert!(msg.contains("agy-ws claim <repo>"));
    assert!(msg.contains("agy-ws release <repo>"));
    assert!(msg.contains("$ANTIGRAVITY_CONVERSATION_ID"));

    let wire: Value = serde_json::from_slice(&fx.hook_io(&event("SessionStart", "conv-wire")))
        .expect("valid json");
    assert!(
        wire["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .is_some_and(|s| s.contains("agy-ws claim"))
    );

    assert_eq!(
        fx.hook(&event("PreInvocation", "conv-a")),
        HookOutput::Empty
    );

    // After claiming a lease, PreInvocation emits a compact status without full boilerplate.
    let lease_a = fx
        .pool
        .claim_with(
            &repo("nix-config"),
            &conv("conv-a"),
            FetchPolicy::Skip,
            at(1_700_000_000),
        )
        .expect("claim conv-a");
    let HookOutput::InjectSystemMessage(compact_msg) = fx.hook(&event("PreInvocation", "conv-a"))
    else {
        panic!("expected compact InjectSystemMessage after lease claim");
    };
    assert!(compact_msg.contains("Leased jj workspace(s): nix-config ->"));
    assert!(compact_msg.contains(&lease_a.path.display().to_string()));
    assert!(!compact_msg.contains("Do all edits and `jj` commands"));
    assert_eq!(
        fx.hook(&event("PreInvocation", "conv-a")),
        HookOutput::Empty
    );

    // Modifying the slot changes the state key and emits a compact update.
    fs::write(lease_a.path.join("README.md"), "updated\n").expect("dirty slot");
    let HookOutput::InjectSystemMessage(dirty_msg) = fx.hook(&event("PreInvocation", "conv-a"))
    else {
        panic!("expected compact InjectSystemMessage after slot change");
    };
    assert!(dirty_msg.contains("(modified)"));
    assert!(!dirty_msg.contains("Do all edits and `jj` commands"));
    assert_eq!(
        fx.hook(&event("PreInvocation", "conv-a")),
        HookOutput::Empty
    );

    // A new CHECKPOINT triggers full orientation again.
    fs::write(
        &transcript,
        "{\"type\":\"USER_MESSAGE\"}\n{\"type\":\"CHECKPOINT\"}\n",
    )
    .unwrap();
    let HookOutput::InjectSystemMessage(full_after_cp) = fx.hook(&event("PreInvocation", "conv-a"))
    else {
        panic!("expected full InjectSystemMessage after checkpoint");
    };
    assert!(full_after_cp.contains("Do all edits and `jj` commands"));
    fs::write(
        &transcript,
        "{\"type\":\"USER_MESSAGE\"}\n{\"type\":\"CHECKPOINT\"}\n{\"type\":\"USER_MESSAGE\"}\n",
    )
    .unwrap();
    assert_eq!(
        fx.hook(&event("PreInvocation", "conv-a")),
        HookOutput::Empty
    );
}

#[test]
fn hooks_file_tool_guards() {
    let fx = TestFixture::new();
    let readme = fx.repo_dir.join("README.md");
    assert!(matches!(
        fx.pre_tool("conv-a", "edit_file", &json!({ "Path": readme })),
        HookOutput::Deny { .. }
    ));
    assert_eq!(
        fx.pre_tool(
            "conv-a",
            "edit_file",
            &json!({ "Path": fx.plain_dir.join("sensor.yaml") })
        ),
        HookOutput::Neutral
    );
    let lease_a = fx
        .pool
        .claim(&repo("nix-config"), &conv("conv-a"))
        .expect("claim a");
    let slot_readme = lease_a.path.join("README.md");
    assert_eq!(
        fx.pre_tool("conv-a", "write_file", &json!({ "Path": slot_readme })),
        HookOutput::Neutral
    );
    assert!(matches!(
        fx.pre_tool("conv-b", "write_file", &json!({ "Path": slot_readme })),
        HookOutput::Deny { .. }
    ));
}

#[test]
fn hooks_shell_bypass_guards() {
    let fx = TestFixture::new();
    let lease_a = fx
        .pool
        .claim(&repo("nix-config"), &conv("conv-a"))
        .expect("claim a");
    let r = fx.repo_dir.display();

    for cmd in [
        format!("cd {r} && jj --no-pager new"),
        format!("cd {r} && jj --no-pager st 2>&1"),
        format!("cd {r} && jj --no-pager log -n 5 | head -n 5"),
        format!("(cd {r} && jj new)"),
        format!("echo ok | jj -R {r} new"),
        format!("timeout 10 jj -R {r} commit -m x"),
        format!("bash -c 'cd {r} && jj new'"),
        format!("bash -euo pipefail -c 'cd {r} && jj new'"),
        format!("cd {r} && 2>/dev/null jj new"),
        format!("echo `cd {r} && jj new`"),
        format!("git --git-dir={r}/.git commit -m x"),
        format!("env -C {r} jj new"),
        format!("cd {r} && jj new &"),
    ] {
        let out = fx.pre_tool("conv-a", "run_command", &json!({ "CommandLine": cmd }));
        assert!(
            matches!(out, HookOutput::Deny { .. }),
            "expected Deny for {cmd}, got {out:?}"
        );
    }

    for (cwd, cmd) in [
        (
            &fx.root,
            format!("cd {r} && jj --no-pager --ignore-working-copy st 2>&1"),
        ),
        (
            &fx.root,
            format!("cd {r} && jj --no-pager --ignore-working-copy log -n 5 | head -n 5"),
        ),
        (
            &lease_a.path,
            format!("(cd {r} && jj --ignore-working-copy st) && jj new"),
        ),
        (&fx.root, "agy-ws claim nix-config --conv conv-a".to_owned()),
    ] {
        let out = fx.pre_tool(
            "conv-a",
            "run_command",
            &json!({ "CommandLine": cmd, "Cwd": cwd }),
        );
        assert_eq!(out, HookOutput::Neutral, "expected Neutral for {cmd}");
    }
}

#[test]
fn hooks_wire_formats_and_stop_auto_release() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let lease_a = fx.pool.claim(&r, &conv("conv-a")).expect("claim a");

    let neutral = fx.hook_io(&json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-a",
        "cwd": fx.root, "workspacePaths": [fx.root],
        "toolCall": { "name": "run_command", "args": { "CommandLine": "ls" } }
    }));
    assert_eq!(neutral, b"");

    let deny_bytes = fx.hook_io(&json!({
        "hookEventName": "PreToolUse", "conversationId": "conv-a",
        "cwd": fx.root, "workspacePaths": [fx.root],
        "toolCall": { "name": "edit_file", "args": { "Path": fx.repo_dir.join("README.md") } }
    }));
    let deny_json: Value = serde_json::from_slice(&deny_bytes).expect("deny json");
    assert_eq!(deny_json["decision"], "deny");
    assert!(deny_json["reason"].as_str().is_some_and(|s| !s.is_empty()));

    let stop = json!({
        "hookEventName": "Stop", "conversationId": "conv-a",
        "cwd": fx.root, "workspacePaths": [fx.root], "fullyIdle": true,
    });
    fs::write(lease_a.path.join("README.md"), "dirty\n").expect("dirty write");
    assert_eq!(fx.hook_io(&stop), b"{}\n");
    assert_eq!(
        fx.pool.status().repos.get("nix-config").unwrap().slots[0].conversation_id,
        Some(conv("conv-a"))
    );

    run_jj(&["new", "root()"], &lease_a.path, &fx.home);
    assert_eq!(fx.hook(&stop), HookOutput::Empty);
    assert_eq!(
        fx.pool.status().repos.get("nix-config").unwrap().slots[0].conversation_id,
        None
    );
}

#[test]
fn claim_reuse_fast_forwards_slot_and_canonical_and_cleans_result_symlinks() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    symlink("/nix/store/fake-out", l1.path.join("result")).expect("result symlink");
    symlink(&fx.plain_dir, l1.path.join("result-1")).expect("result-1 symlink");
    fs::write(l1.path.join("result-keep"), "keep\n").expect("write result-keep");
    fs::create_dir_all(l1.path.join("result-dir")).expect("mkdir result-dir");
    // Ignore leftover files so the slot stays clean for reuse.
    fs::write(l1.path.join(".gitignore"), "result\nresult-*\n").expect("write gitignore");
    run_jj(&["commit", "-m", "ignore result"], &l1.path, &fx.home);
    fx.pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect("release");

    fx.setup_origin_with_second_commit();
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");

    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 10))
        .expect("claim 2");
    assert_eq!(l2.slot.get(), 1);
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "second");
    assert_eq!(parent_commit_desc(&l2.path, &fx.home), "second");
    assert!(fs::symlink_metadata(l2.path.join("result")).is_err());
    assert!(fs::symlink_metadata(l2.path.join("result-1")).is_err());
    assert!(l2.path.join("result-keep").is_file());
    assert!(l2.path.join("result-dir").is_dir());
}

#[test]
fn claim_reclaim_same_conversation_does_not_disturb_active_slot() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    fx.setup_origin_with_second_commit();
    // Claim with no fetch so slot-1 starts on `initial`.
    let l1 = fx
        .pool
        .claim_with(&r, &conv("conv-1"), FetchPolicy::Skip, at(now))
        .expect("claim 1");
    symlink("/nix/store/active-out", l1.path.join("result")).expect("result symlink");

    let l1_again = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now + 5))
        .expect("reclaim 1");
    assert_eq!(l1_again.slot.get(), 1);
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");
    assert_eq!(parent_commit_desc(&l1_again.path, &fx.home), "initial");
    assert!(fs::symlink_metadata(l1_again.path.join("result")).is_ok());
}

#[test]
fn dirty_canonical_checkout_is_untouched_by_sync_and_claim() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    let _l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    fx.pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect("release");
    fx.setup_origin_with_second_commit();
    fs::write(fx.repo_dir.join("wip.txt"), "dirty\n").expect("dirty canonical");

    let reports = fx
        .pool
        .sync(Some(&r), FetchPolicy::Fetch)
        .expect("sync dirty canonical");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].fetch, FetchOutcome::Fetched);
    assert_eq!(reports[0].canonical, CanonicalSync::SkippedDirty);
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("wip.txt")).unwrap(),
        "dirty\n"
    );

    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 10))
        .expect("claim 2");
    assert_eq!(l2.slot.get(), 1);
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");
    assert_eq!(parent_commit_desc(&l2.path, &fx.home), "second");
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("wip.txt")).unwrap(),
        "dirty\n"
    );
}

#[test]
fn local_only_repo_without_origin_succeeds_under_claim_and_sync() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);

    let reports = fx
        .pool
        .sync(Some(&r), FetchPolicy::Fetch)
        .expect("sync local-only");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].fetch, FetchOutcome::NoRemote);
    assert_eq!(reports[0].canonical, CanonicalSync::NoBase);
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");

    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    assert!(
        l1.path.join("README.md").is_file(),
        "local-only slot should base off @- rather than empty root()"
    );
    assert_eq!(parent_commit_desc(&l1.path, &fx.home), "initial");
    fx.pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect("release");
    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 5))
        .expect("claim 2");
    assert_eq!(l2.slot, l1.slot);
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");
    assert_eq!(parent_commit_desc(&l2.path, &fx.home), "initial");
}

#[test]
fn sync_propagates_fetch_error_while_claim_warns_and_proceeds() {
    let fx = TestFixture::new();
    let r = repo("nix-config");
    let missing = fx.base.join("does-not-exist.git");
    run_jj(
        &[
            "git",
            "remote",
            "add",
            "origin",
            missing.to_str().expect("utf8 path"),
        ],
        &fx.repo_dir,
        &fx.home,
    );

    let err = fx
        .pool
        .sync(Some(&r), FetchPolicy::Fetch)
        .expect_err("sync should fail on broken origin");
    assert!(matches!(err, PoolError::JjCommandFailed { .. }));

    let lease = fx
        .pool
        .claim(&r, &conv("conv-offline"))
        .expect("claim offline");
    assert_eq!(lease.slot.get(), 1);
}

#[test]
fn cli_conv_env_default_override_no_fetch_and_sync() {
    let fx = TestFixture::new();
    fx.setup_origin_with_second_commit();

    let missing_conv = fx.run_cli(&["claim", "nix-config"], None);
    assert!(!missing_conv.status.success());

    let env_claim = fx.run_cli(&["claim", "nix-config", "--no-fetch"], Some("env-conv"));
    assert!(
        env_claim.status.success(),
        "claim failed: {}",
        String::from_utf8_lossy(&env_claim.stderr)
    );
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "initial");
    assert_eq!(
        fx.pool.leases_for(&conv("env-conv")).len(),
        1,
        "lease should belong to ANTIGRAVITY_CONVERSATION_ID"
    );

    let override_claim = fx.run_cli(
        &[
            "claim",
            "nix-config",
            "--conv",
            "override-conv",
            "--no-fetch",
        ],
        Some("env-conv"),
    );
    assert!(
        override_claim.status.success(),
        "override claim failed: {}",
        String::from_utf8_lossy(&override_claim.stderr)
    );
    assert_eq!(fx.pool.leases_for(&conv("override-conv")).len(), 1);

    let env_release = fx.run_cli(&["release", "nix-config"], Some("override-conv"));
    assert!(
        env_release.status.success(),
        "release failed: {}",
        String::from_utf8_lossy(&env_release.stderr)
    );
    assert_eq!(fx.pool.leases_for(&conv("override-conv")), [] as [Lease; 0]);

    let sync_out = fx.run_cli(&["sync", "--repo", "nix-config"], None);
    assert!(
        sync_out.status.success(),
        "sync failed: {}",
        String::from_utf8_lossy(&sync_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&sync_out.stdout);
    assert!(stdout.contains("fetch=fetched"), "{stdout}");
    assert!(
        stdout.contains("canonical=advanced to main@origin"),
        "{stdout}"
    );
    assert_eq!(parent_commit_desc(&fx.repo_dir, &fx.home), "second");

    let sync_skip = fx.run_cli(&["sync", "--repo", "nix-config", "--no-fetch"], None);
    assert!(sync_skip.status.success());
    let skip_stdout = String::from_utf8_lossy(&sync_skip.stdout);
    assert!(skip_stdout.contains("fetch=fetch-skipped"), "{skip_stdout}");
    assert!(
        skip_stdout.contains("canonical=up-to-date"),
        "{skip_stdout}"
    );
}

#[test]
fn corrupt_lease_blocks_double_lease_and_prune_and_shows_in_status() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");
    let lease_file = fx.pool.config().lease_file(&r, l1.slot);
    fs::write(&lease_file, "{corrupt json").expect("corrupt lease file");

    let status = fx.pool.status_at(at(now + 10));
    let slot1 = &status
        .repos
        .get("nix-config")
        .expect("nix-config repo in status")
        .slots[0];
    assert_eq!(slot1.state, agy_ws::pool::WorkspaceState::Broken);
    assert!(slot1.lease_error.is_some());

    let l2 = fx
        .pool
        .claim_at(&r, &conv("conv-2"), at(now + 10_000))
        .expect("claim 2");
    assert_eq!(
        l2.slot.get(),
        2,
        "must never double-lease slot with corrupt lease"
    );
    assert!(lease_file.exists(), "corrupt lease file must not be GC'd");

    fx.pool
        .release(&r, &conv("conv-2"), ReleaseMode::IfClean)
        .expect("release 2");
    let pruned = fx
        .pool
        .prune_at(Some(&r), 0, at(now + 10_005))
        .expect("prune");
    assert_eq!(pruned, vec![l2.path]);
    assert!(
        l1.path.is_dir(),
        "slot with corrupt lease must not be pruned"
    );
}

#[test]
fn prune_rejects_invalid_explicit_repo_and_removes_broken_slot_without_jj() {
    let fx = TestFixture::new();
    let bad = repo("esphome-configs");
    let err = fx
        .pool
        .prune_at(Some(&bad), 0, at(1_700_000_000))
        .expect_err("non-canonical explicit repo must error");
    assert!(matches!(err, PoolError::NotCanonicalRepo(_)));

    let r = repo("nix-config");
    let broken_dir = fx.pool.config().worktrees_dir().join(&r).join("slot-1");
    fs::create_dir_all(&broken_dir).expect("create broken slot dir without .jj");
    let removed = fx
        .pool
        .prune_at(Some(&r), 2, at(1_700_000_000))
        .expect("prune broken dir");
    assert_eq!(removed, vec![broken_dir.clone()]);
    assert!(!broken_dir.exists());
}

#[test]
fn status_shows_orphan_lease_and_umbrella_session_stays_active_inside_slot() {
    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");

    // Umbrella session with cwd inside a pooled slot must still guard canonical repo and auto-release on Stop.
    let deny = fx.hook(&json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-1",
        "cwd": l1.path,
        "workspacePaths": [fx.root],
        "toolCall": { "name": "edit_file", "args": { "Path": fx.repo_dir.join("README.md") } }
    }));
    assert!(matches!(deny, HookOutput::Deny { .. }));

    // Delete slot dir without removing lease -> status surfaces orphan lease as Broken.
    fs::remove_dir_all(&l1.path).expect("remove slot dir");
    let status = fx.pool.status_at(at(now + 5));
    let slot1 = &status
        .repos
        .get("nix-config")
        .expect("nix-config repo in status")
        .slots[0];
    assert_eq!(slot1.state, agy_ws::pool::WorkspaceState::Broken);
    assert_eq!(slot1.conversation_id, Some(conv("conv-1")));
    assert!(slot1.lease_error.is_some());
}

#[test]
fn hook_counts_checkpoints_past_invalid_utf8_and_accepts_snake_case_fields() {
    let fx = TestFixture::new();
    let transcript = fx.home.join("mixed.jsonl");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"{\"type\":\"USER_MESSAGE\",\"bad\":\"");
    bytes.extend_from_slice(&[0xff, 0xfe]);
    bytes.extend_from_slice(b"\"}\n{\"type\":\"CHECKPOINT\"}\n");
    fs::write(&transcript, bytes).expect("write mixed transcript");

    let event = json!({
        "hook_event_name": "SessionStart",
        "conversation_id": "conv-snake",
        "invocation_num": 0,
        "cwd": fx.root,
        "workspace_paths": [fx.root],
        "transcript_path": transcript,
    });
    assert!(matches!(
        fx.hook(&event),
        HookOutput::InjectSystemMessage(_)
    ));
    let pre = json!({
        "hook_event_name": "PreInvocation",
        "conversation_id": "conv-snake",
        "invocation_num": 0,
        "cwd": fx.root,
        "workspace_paths": [fx.root],
        "transcript_path": transcript,
    });
    assert_eq!(fx.hook(&pre), HookOutput::Empty);

    let mut bytes2 = fs::read(&transcript).expect("read mixed");
    bytes2.extend_from_slice(b"{\"type\":\"CHECKPOINT\"}\n");
    fs::write(&transcript, bytes2).expect("append checkpoint");
    assert!(matches!(fx.hook(&pre), HookOutput::InjectSystemMessage(_)));
}

#[test]
fn release_propagates_non_not_found_unlink_error_and_broken_error_mentions_broken() {
    use std::os::unix::fs::PermissionsExt;

    let fx = TestFixture::new();
    let (r, now) = (repo("nix-config"), 1_700_000_000);
    let l1 = fx
        .pool
        .claim_at(&r, &conv("conv-1"), at(now))
        .expect("claim 1");

    // Corrupt `.jj/repo` while keeping `.jj` present so `is_valid_slot_dir` is true
    // and `workspace_state` returns `WorkspaceState::Broken`.
    let jj_repo = l1.path.join(".jj/repo");
    let orig_repo = fs::read(&jj_repo).expect("read .jj/repo");
    fs::write(&jj_repo, "/nonexistent/jj-repo").expect("corrupt .jj/repo");
    let broken_err = fx
        .pool
        .release(&r, &conv("conv-1"), ReleaseMode::IfClean)
        .expect_err("broken workspace must refuse IfClean release");
    fs::write(&jj_repo, orig_repo).expect("restore .jj/repo");
    assert!(
        matches!(
            broken_err,
            PoolError::DirtyWorkspace {
                state: agy_ws::pool::WorkspaceState::Broken,
                ..
            }
        ),
        "expected DirtyWorkspace(Broken), got {broken_err:?}"
    );
    let broken_msg = broken_err.to_string();
    assert!(
        broken_msg.contains("broken") && broken_msg.contains("update-stale"),
        "unexpected broken error message: {broken_msg}"
    );

    // Making the repo lease directory read-only forces `remove_file` to fail with EACCES
    // when running unprivileged (root bypasses directory write bits).
    let lease_file = fx.pool.config().lease_file(&r, l1.slot);
    let orig_json = fs::read(&lease_file).expect("read lease");
    let repo_lease_dir = lease_file.parent().expect("parent");
    let saved_mode = fs::metadata(repo_lease_dir).expect("meta").permissions();
    fs::set_permissions(repo_lease_dir, fs::Permissions::from_mode(0o500)).expect("chmod 0500");
    let release_res = fx.pool.release(&r, &conv("conv-1"), ReleaseMode::IfClean);
    fs::set_permissions(repo_lease_dir, saved_mode).expect("restore perms");
    assert_eq!(
        fs::read(&lease_file).expect("lease still readable"),
        orig_json
    );
    if is_non_root() {
        assert!(
            matches!(release_res, Err(PoolError::Io(_))),
            "got {release_res:?}"
        );
    }
}

fn is_non_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|s| s.trim() != "0")
}

fn seed_conversations_db(db_path: &Path, pairs: &[(&str, &str)]) {
    let mut sql = String::from(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (\
           conversation_id TEXT PRIMARY KEY,\
           parent_conversation_id TEXT NOT NULL DEFAULT ''\
         );",
    );
    for (child, parent) in pairs {
        writeln!(
            sql,
            "INSERT OR REPLACE INTO conversation_summaries(conversation_id, parent_conversation_id) \
             VALUES ('{child}', '{parent}');"
        )
        .expect("append sql");
    }
    let out = Command::new("sqlite3")
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("seed conversation_summaries.db");
    assert!(
        out.status.success(),
        "sqlite3 seed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn subagent_inherits_ancestor_lease_without_owning_stop_release() {
    let fx = TestFixture::new();
    let db = fx.base.join("conversation_summaries.db");
    seed_conversations_db(
        &db,
        &[
            ("parent-1", ""),
            ("child-1", "parent-1"),
            ("grandchild-1", "child-1"),
            ("unrelated-1", ""),
        ],
    );

    let lease = fx
        .pool
        .claim(&repo("nix-config"), &conv("parent-1"))
        .expect("parent claim");
    let slot_readme = lease.path.join("README.md");

    // Direct child and grandchild may edit and run commands in the parent's slot.
    for id in ["child-1", "grandchild-1"] {
        assert_eq!(
            fx.pre_tool(id, "edit_file", &json!({ "Path": slot_readme })),
            HookOutput::Neutral,
            "expected {id} to inherit parent lease"
        );
        assert_eq!(
            fx.pre_tool(
                id,
                "run_command",
                &json!({ "CommandLine": format!("cd {} && jj new", lease.path.display()) })
            ),
            HookOutput::Neutral,
            "expected {id} to run jj in parent slot"
        );
    }

    // Unrelated session is still denied.
    assert!(matches!(
        fx.pre_tool("unrelated-1", "edit_file", &json!({ "Path": slot_readme })),
        HookOutput::Deny { .. }
    ));

    // Stopping the child must not release the parent's lease even when parked.
    run_jj(&["new", "root()"], &lease.path, &fx.home);
    assert_eq!(
        fx.hook(&json!({
            "hookEventName": "Stop",
            "conversationId": "child-1",
            "cwd": fx.root,
            "workspacePaths": [fx.root],
            "fullyIdle": true,
        })),
        HookOutput::Empty
    );
    assert_eq!(
        fx.pool.status().repos.get("nix-config").unwrap().slots[0].conversation_id,
        Some(conv("parent-1"))
    );

    // `path` and `run` work seamlessly for both parent and descendant subagents.
    let child_path = fx.run_cli(&["path", "nix-config"], Some("grandchild-1"));
    assert!(child_path.status.success());
    assert_eq!(
        String::from_utf8_lossy(&child_path.stdout).trim(),
        lease.path.display().to_string()
    );
}

#[test]
fn cli_path_and_run_execute_in_leased_slot_and_propagate_exit_code() {
    let fx = TestFixture::new();

    let missing = fx.run_cli(&["path", "nix-config"], Some("conv-run"));
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("no active lease"),
        "stderr={}",
        String::from_utf8_lossy(&missing.stderr)
    );

    let lease = fx
        .pool
        .claim(&repo("nix-config"), &conv("conv-run"))
        .expect("claim");

    let path_out = fx.run_cli(&["path", "nix-config"], Some("conv-run"));
    assert!(path_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&path_out.stdout).trim(),
        lease.path.display().to_string()
    );

    let run_pwd = fx.run_cli(&["run", "nix-config", "--", "pwd"], Some("conv-run"));
    assert!(run_pwd.status.success());
    assert_eq!(
        String::from_utf8_lossy(&run_pwd.stdout).trim(),
        lease.path.display().to_string()
    );

    let run_fail = fx.run_cli(
        &["run", "nix-config", "--", "sh", "-c", "exit 42"],
        Some("conv-run"),
    );
    assert_eq!(run_fail.status.code(), Some(42));
}

#[test]
fn claim_symlinks_worktree_includes_and_rejects_unsafe_paths() {
    let fx = TestFixture::new();
    fx.setup_origin_with_second_commit();
    // Create untracked local files and a `.worktreeinclude` in canonical repo.
    fs::write(fx.repo_dir.join(".gitignore"), "secrets.yaml\nlocal/\n").expect("gitignore");
    run_jj(
        &["commit", "-m", "ignore local files"],
        &fx.repo_dir,
        &fx.home,
    );

    fs::write(fx.repo_dir.join("secrets.yaml"), "wifi: hunter2\n").expect("secrets");
    fs::create_dir_all(fx.repo_dir.join("local")).expect("local dir");
    fs::write(fx.repo_dir.join("local/dev.env"), "TOKEN=1\n").expect("dev.env");
    fs::write(
        fx.repo_dir.join(".worktreeinclude"),
        "# comment\nlocal/dev.env\n../escape.txt\n/etc/passwd\n.git/config\nREADME.md\n",
    )
    .expect("worktreeinclude");

    let includes_json = fx.base.join("includes.json");
    fs::write(
        &includes_json,
        serde_json::to_string(&json!({ "nix-config": ["secrets.yaml"] })).unwrap(),
    )
    .expect("includes.json");

    let pool = WorkspacePool::new(fx.pool.config().clone().with_includes_file(&includes_json));
    let (lease, warnings) = pool
        .claim_with_warnings(
            &repo("nix-config"),
            &conv("conv-inc"),
            FetchPolicy::Skip,
            at(1_700_000_000),
        )
        .expect("claim with includes");

    assert!(warnings.iter().any(|w| w.contains("../escape.txt")));
    assert!(warnings.iter().any(|w| w.contains("/etc/passwd")));
    assert!(warnings.iter().any(|w| w.contains(".git/config")));

    assert!(
        fs::symlink_metadata(lease.path.join("secrets.yaml"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(lease.path.join("secrets.yaml")).unwrap(),
        "wifi: hunter2\n"
    );
    assert!(
        fs::symlink_metadata(lease.path.join("local/dev.env"))
            .unwrap()
            .is_symlink()
    );
    // Tracked file already present in slot must not be overwritten with a symlink.
    assert!(
        !fs::symlink_metadata(lease.path.join("README.md"))
            .unwrap()
            .is_symlink()
    );
}
