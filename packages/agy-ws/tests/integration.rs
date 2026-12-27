//! Integration tests for `agy-ws` workspace pooling and Antigravity hooks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

use agy_ws::hook::handle_hook_payload;
use agy_ws::pool::{
    PoolConfig, claim_workspace, discover_canonical_repos, pool_status, prune_workspaces,
    release_workspace,
};

struct TestFixture {
    _tmp: TempDir,
    home: PathBuf,
    root: PathBuf,
    repo_dir: PathBuf,
    plain_dir: PathBuf,
    config: PoolConfig,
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

        let config = PoolConfig {
            root: root.clone(),
            state_dir: state,
            brain_dir: brain,
            stale_seconds: 60.0,
        };

        Self {
            _tmp: tmp,
            home,
            root,
            repo_dir,
            plain_dir,
            config,
        }
    }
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
    assert_eq!(discover_canonical_repos(&fx.config), vec!["nix-config"]);
}

#[test]
fn claim_idempotent_concurrent_and_reuse() {
    let fx = TestFixture::new();
    let now = 1_700_000_000.0;

    let l1 = claim_workspace(&fx.config, "nix-config", "conv-1", Some(now)).expect("claim 1");
    assert_eq!(l1.slot, 1);
    assert!(Path::new(&l1.path).is_dir());

    let l1_again =
        claim_workspace(&fx.config, "nix-config", "conv-1", Some(now + 5.0)).expect("re-claim 1");
    assert_eq!(l1_again.slot, 1);
    assert_eq!(l1_again.path, l1.path);

    let l2 =
        claim_workspace(&fx.config, "nix-config", "conv-2", Some(now + 10.0)).expect("claim 2");
    assert_eq!(l2.slot, 2);
    assert_ne!(l2.path, l1.path);

    assert!(release_workspace(&fx.config, "nix-config", "conv-1", false, false).expect("release"));
    let l3 =
        claim_workspace(&fx.config, "nix-config", "conv-3", Some(now + 20.0)).expect("claim 3");
    assert_eq!(l3.slot, 1);
}

#[test]
fn dirty_slot_is_never_reclaimed_or_released_without_force() {
    let fx = TestFixture::new();
    let now = 1_700_000_000.0;

    let l1 = claim_workspace(&fx.config, "nix-config", "conv-1", Some(now)).expect("claim 1");
    fs::write(Path::new(&l1.path).join("README.md"), "wip edit\n").expect("dirty write");

    assert!(release_workspace(&fx.config, "nix-config", "conv-1", false, false).is_err());

    let l2 =
        claim_workspace(&fx.config, "nix-config", "conv-2", Some(now + 10_000.0)).expect("claim 2");
    assert_eq!(l2.slot, 2);
}

#[test]
fn stale_clean_slot_is_reclaimed() {
    let fx = TestFixture::new();
    let now = 1_700_000_000.0;

    let l1 = claim_workspace(&fx.config, "nix-config", "conv-1", Some(now)).expect("claim 1");
    assert_eq!(l1.slot, 1);

    let l2 =
        claim_workspace(&fx.config, "nix-config", "conv-2", Some(now + 120.0)).expect("claim 2");
    assert_eq!(l2.slot, 1);
    assert_eq!(l2.conversation_id, "conv-2");
}

#[test]
fn prune_keeps_warm_clean_slots_and_protects_leased() {
    let fx = TestFixture::new();
    let now = 1_700_000_000.0;

    let l1 = claim_workspace(&fx.config, "nix-config", "conv-1", Some(now)).expect("claim 1");
    let l2 = claim_workspace(&fx.config, "nix-config", "conv-2", Some(now)).expect("claim 2");
    let l3 = claim_workspace(&fx.config, "nix-config", "conv-3", Some(now)).expect("claim 3");
    release_workspace(&fx.config, "nix-config", "conv-1", false, false).expect("rel 1");
    release_workspace(&fx.config, "nix-config", "conv-2", false, false).expect("rel 2");
    release_workspace(&fx.config, "nix-config", "conv-3", false, false).expect("rel 3");

    let removed =
        prune_workspaces(&fx.config, Some("nix-config"), 2, Some(now + 5.0)).expect("prune");
    assert_eq!(removed, vec![l3.path.clone()]);
    assert!(Path::new(&l1.path).is_dir());
    assert!(Path::new(&l2.path).is_dir());
    assert!(!Path::new(&l3.path).exists());

    let status = pool_status(&fx.config, Some(now + 5.0));
    assert_eq!(status.repos["nix-config"].slots.len(), 2);
}

#[test]
fn hooks_out_of_scope_are_neutral() {
    let fx = TestFixture::new();
    let ha_ws = fx.home.join("ha-monitor/workspace");
    let pre_tool = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-ha",
        "cwd": ha_ws.to_string_lossy(),
        "workspacePaths": [ha_ws.to_string_lossy()],
        "toolCall": {
            "name": "write_file",
            "args": { "Path": fx.repo_dir.join("README.md").to_string_lossy() }
        }
    });
    assert_eq!(handle_hook_payload(&pre_tool, &fx.config), None);

    let sess = json!({
        "hookEventName": "SessionStart",
        "conversationId": "conv-ha",
        "cwd": ha_ws.to_string_lossy(),
        "workspacePaths": [ha_ws.to_string_lossy()]
    });
    assert_eq!(
        handle_hook_payload(&sess, &fx.config).as_deref(),
        Some("{}")
    );
}

#[test]
fn hooks_session_start_and_pre_tool_use() {
    let fx = TestFixture::new();
    let root_str = fx.root.to_string_lossy().into_owned();

    // SessionStart injects guidance
    let out = handle_hook_payload(
        &json!({
            "hookEventName": "SessionStart",
            "conversationId": "conv-a",
            "cwd": root_str,
            "workspacePaths": [root_str]
        }),
        &fx.config,
    )
    .expect("SessionStart output");
    let parsed: Value = serde_json::from_str(&out).expect("parse SessionStart json");
    let msg = parsed["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("systemMessage text");
    assert!(msg.contains("agy-ws claim"));

    // PreToolUse denies editing canonical nix-config
    let deny_canonical = handle_hook_payload(
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-a",
            "cwd": root_str,
            "workspacePaths": [root_str],
            "toolCall": {
                "name": "edit_file",
                "args": { "Path": fx.repo_dir.join("README.md").to_string_lossy() }
            }
        }),
        &fx.config,
    )
    .expect("deny canonical");
    assert_eq!(
        serde_json::from_str::<Value>(&deny_canonical).unwrap()["decision"],
        "deny"
    );

    // PreToolUse allows editing non-jj esphome-configs (neutral None)
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": root_str,
                "workspacePaths": [root_str],
                "toolCall": {
                    "name": "edit_file",
                    "args": { "Path": fx.plain_dir.join("sensor.yaml").to_string_lossy() }
                }
            }),
            &fx.config,
        ),
        None
    );

    // Claim slot-1 for conv-a
    let lease_a = claim_workspace(&fx.config, "nix-config", "conv-a", None).expect("claim a");

    // conv-a can edit inside its own slot-1 (neutral None)
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": root_str,
                "workspacePaths": [root_str],
                "toolCall": {
                    "name": "write_file",
                    "args": { "Path": Path::new(&lease_a.path).join("README.md").to_string_lossy() }
                }
            }),
            &fx.config,
        ),
        None
    );

    // conv-b is denied editing conv-a's slot-1
    let deny_other = handle_hook_payload(
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-b",
            "cwd": root_str,
            "workspacePaths": [root_str],
            "toolCall": {
                "name": "write_file",
                "args": { "Path": Path::new(&lease_a.path).join("README.md").to_string_lossy() }
            }
        }),
        &fx.config,
    )
    .expect("deny other");
    assert_eq!(
        serde_json::from_str::<Value>(&deny_other).unwrap()["decision"],
        "deny"
    );
}

#[test]
fn hooks_run_command_and_stop_auto_release() {
    let fx = TestFixture::new();
    let root_str = fx.root.to_string_lossy().into_owned();
    let lease_a = claim_workspace(&fx.config, "nix-config", "conv-a", None).expect("claim a");

    // Mutating jj command in canonical repo is denied; read-only jj st is allowed
    let deny_jj = handle_hook_payload(
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-a",
            "cwd": root_str,
            "workspacePaths": [root_str],
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": format!("cd {} && jj --no-pager new", fx.repo_dir.display()) }
            }
        }),
        &fx.config,
    )
    .expect("deny mutating jj");
    assert_eq!(
        serde_json::from_str::<Value>(&deny_jj).unwrap()["decision"],
        "deny"
    );

    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-a",
                "cwd": root_str,
                "workspacePaths": [root_str],
                "toolCall": {
                    "name": "run_command",
                    "args": { "CommandLine": format!("cd {} && jj --no-pager st", fx.repo_dir.display()) }
                }
            }),
            &fx.config,
        ),
        None
    );

    // Dirty slot -> Stop preserves lease
    fs::write(Path::new(&lease_a.path).join("README.md"), "dirty\n").expect("dirty write");
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-a",
                "cwd": root_str,
                "workspacePaths": [root_str],
                "fullyIdle": true
            }),
            &fx.config,
        )
        .as_deref(),
        Some("{}")
    );
    assert_eq!(
        pool_status(&fx.config, None).repos["nix-config"].slots[0]
            .conversation_id
            .as_deref(),
        Some("conv-a")
    );

    // Park @ cleanly on root() -> Stop auto-releases lease
    run_jj(&["new", "root()"], Path::new(&lease_a.path), &fx.home);
    assert_eq!(
        handle_hook_payload(
            &json!({
                "hookEventName": "Stop",
                "conversationId": "conv-a",
                "cwd": root_str,
                "workspacePaths": [root_str],
                "fullyIdle": true
            }),
            &fx.config,
        )
        .as_deref(),
        Some("{}")
    );
    assert_eq!(
        pool_status(&fx.config, None).repos["nix-config"].slots[0].conversation_id,
        None
    );
}
