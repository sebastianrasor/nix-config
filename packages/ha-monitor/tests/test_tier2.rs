//! Integration tests for `Tier2Investigator`, MCP config derivation, and `MonitorConfig`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::DateTime;
use ha_monitor::Severity;
use ha_monitor::config::{ConfigError, MonitorConfig};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::ops::LiveAuditContext;
use ha_monitor::tier1::{Tier1Action, Tier1Verdict};
use ha_monitor::tier2::{
    CommandOutput, CommandRunner, EAGER_MCP_TOOLS, MAX_ARGV_PROMPT_BYTES, ProcessRunner,
    READONLY_MCP_TOOLS, Tier2Error, Tier2Investigator, archive_and_clean_conversation,
    parse_agy_output, sync_readonly_mcp_config,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use url::Url;

struct FnRunner<F>(F);

impl<F> CommandRunner for FnRunner<F>
where
    F: Fn(&[String], &Path, Duration) -> Result<CommandOutput, Tier2Error> + Send + Sync,
{
    fn run(
        &self,
        args: &[String],
        cwd: &Path,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<CommandOutput, Tier2Error>> + Send {
        std::future::ready((self.0)(args, cwd, timeout))
    }
}

fn make_inv<R: CommandRunner>(dir: &Path, runner: R) -> Tier2Investigator<R> {
    Tier2Investigator::new(
        "agy",
        dir,
        dir.join("monitor-settings.json"),
        dir.join("verdict-schema.json"),
    )
    .with_runner(runner)
}

fn ok_envelope(fp: &str) -> String {
    json!({
        "status": "SUCCESS",
        "structured_output": {
            "alert": false,
            "severity": "none",
            "fingerprint": fp,
            "title": "OK",
            "message": "All clean.",
            "evidence": [],
            "suggested_baseline_note": "",
            "proposed_actions": [],
        },
    })
    .to_string()
}

#[test]
fn sync_readonly_mcp_config_sets_0600_and_allowlist() {
    let tmp = tempdir().unwrap();
    let global_cfg = tmp.path().join("global_mcp.json");
    let ws_cfg = tmp.path().join("workspace/.agents/mcp_config.json");
    fs::write(
        &global_cfg,
        json!({
            "mcpServers": {
                "ha-mcp": {
                    "serverUrl": "https://example.invalid/api/webhook/secret",
                    "headers": {"Authorization": "Bearer x"},
                },
                "other-server": {"command": "ignored"},
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(sync_readonly_mcp_config(&global_cfg, &ws_cfg).unwrap());
    let mode = fs::metadata(&ws_cfg).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let written: Value = serde_json::from_str(&fs::read_to_string(&ws_cfg).unwrap()).unwrap();
    let server_keys: Vec<&str> = written["mcpServers"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(server_keys, vec!["ha-mcp"]);
    let ha = &written["mcpServers"]["ha-mcp"];
    let enabled: Vec<&str> = ha["enabledTools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(enabled, READONLY_MCP_TOOLS);
    let eager_keys: HashSet<&str> = ha["tools"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let expected_eager: HashSet<&str> = EAGER_MCP_TOOLS.iter().copied().collect();
    assert_eq!(eager_keys, expected_eager);

    for denied in [
        "ha_call_service",
        "ha_config_set_automation",
        "ha_manage_backup",
        "ha_manage_updates",
        "ha_write_file",
        "ha_delete_file",
        "ha_report_issue",
    ] {
        assert!(!enabled.contains(&denied));
    }
    for tool in [
        "ha_list_services",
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
        "ha_get_app",
        "ha_get_hacs_info",
        "ha_get_zone",
        "ha_list_files",
        "ha_read_file",
    ] {
        assert!(enabled.contains(&tool));
    }
}

#[tokio::test]
async fn parse_agy_output_and_investigate_command() {
    let envelope = json!({
        "status": "SUCCESS",
        "response": "",
        "structured_output": {
            "alert": true,
            "severity": "warning",
            "fingerprint": "back_door_night",
            "title": "Back door unlocked",
            "summary": "Back door unlocked while asleep at 02:14.",
            "message": "Unlocked while asleep.",
            "evidence": ["lock.back_door changed at 02:14"],
            "suggested_baseline_note": "",
            "proposed_actions": [
                {
                    "title": "Lock Back Door",
                    "service": "lock.lock",
                    "entity_id": "lock.back_door",
                }
            ],
        },
    })
    .to_string();

    let verdict = parse_agy_output(&envelope).unwrap();
    assert!(verdict.alert);
    assert_eq!(verdict.severity, Severity::Warning);
    assert_eq!(verdict.fingerprint, "back_door_night");
    assert_eq!(verdict.summary, "Back door unlocked while asleep at 02:14.");
    assert_eq!(verdict.proposed_actions.len(), 1);
    assert_eq!(verdict.proposed_actions[0].service, "lock.lock");
    assert_eq!(verdict.proposed_actions[0].entity_id, "lock.back_door");

    let captured_cmd: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured_cmd);
    let env_clone = envelope;
    let runner = FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
        cap_clone.lock().unwrap().extend(cmd.iter().cloned());
        Ok(CommandOutput {
            returncode: 0,
            stdout: env_clone.clone(),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let inv = make_inv(tmp.path(), runner);
    let result = inv
        .investigate_escalation(
            &[SemanticEvent {
                timestamp: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
                entity_id: "lock.back_door".to_owned(),
                friendly_name: "Back Door Lock".to_owned(),
                kind: EventKind::StateChange,
                old_state: Some("locked".to_owned()),
                new_state: "unlocked".to_owned(),
                detail: "locked -> unlocked".to_owned(),
                urgent: true,
                aliases: vec![],
            }],
            "sleep_state=Asleep",
            &Tier1Verdict {
                action: Tier1Action::Escalate,
                reason: "Door unlocked".to_owned(),
                note: "Check context".to_owned(),
                entities_of_interest: vec!["lock.back_door".to_owned()],
                raw_content: String::new(),
            },
            &[],
        )
        .await
        .unwrap();
    assert_eq!(result.fingerprint, "back_door_night");
    let cmd = captured_cmd.lock().unwrap();
    assert!(cmd.iter().any(|a| a == "--settings"));
    assert!(cmd.iter().any(|a| a == "--json-schema"));
    assert!(cmd.iter().any(|a| a == "gemini-4-neon-medium"));
    let p_idx = cmd.iter().position(|a| a == "-p").unwrap();
    let prompt_text = &cmd[p_idx + 1];
    assert!(prompt_text.contains("state-independent"));
    assert!(prompt_text.contains("while Asleep"));
    assert!(prompt_text.contains("never call ha_manage_*"));
    assert!(prompt_text.contains("human-recognizable alias or load name"));
    assert!(prompt_text.contains("plain-text mobile push preview"));
    let t_idx = cmd.iter().position(|a| a == "--print-timeout").unwrap();
    assert_eq!(cmd[t_idx + 1], "180s");
}

#[test]
fn parse_agy_output_error_raises() {
    let err =
        parse_agy_output(&json!({"status": "ERROR", "error": "boom"}).to_string()).unwrap_err();
    assert!(matches!(err, Tier2Error::AgyFailed(_)));
}

#[tokio::test]
async fn run_baseline_review_resumes_falls_back_and_uses_workspace_baseline_path() {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_clone = Arc::clone(&calls);
    let runner = FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
        calls_clone.lock().unwrap().push(cmd.to_vec());
        if cmd.iter().any(|a| a == "--resume") {
            return Ok(CommandOutput {
                returncode: 1,
                stdout: String::new(),
                stderr: "conversation not found".to_owned(),
            });
        }
        Ok(CommandOutput {
            returncode: 0,
            stdout: json!({
                "status": "SUCCESS",
                "conversation_id": "new-curator-id",
                "response": "1. Proposed rule",
            })
            .to_string(),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let inv = make_inv(tmp.path(), runner);
    let (conv_id, response) = inv
        .run_baseline_review(
            "# Home Baseline",
            &["- `fp1`: Fridge cycles every 26m".to_owned()],
            Some("stale-id"),
            "gemini-4-neon-low",
        )
        .await
        .unwrap();
    assert_eq!(conv_id, "new-curator-id");
    assert_eq!(response, "1. Proposed rule");
    let calls_guard = calls.lock().unwrap();
    assert_eq!(calls_guard.len(), 2);
    assert!(calls_guard[0].iter().any(|a| a == "--resume"));
    assert!(calls_guard[0].iter().any(|a| a == "stale-id"));
    assert!(!calls_guard[1].iter().any(|a| a == "--resume"));
    let p_idx = calls_guard[1].iter().position(|a| a == "-p").unwrap();
    let expected_baseline = tmp.path().join("home-baseline.md");
    assert!(calls_guard[1][p_idx + 1].contains(&expected_baseline.display().to_string()));
    drop(calls_guard);
}

#[tokio::test]
async fn post_audit_followup_runs_in_followup_workspace_and_resumes() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_clone = Arc::clone(&calls);
    let runner = FnRunner(move |cmd: &[String], cwd: &Path, _timeout: Duration| {
        calls_clone
            .lock()
            .unwrap()
            .push((cmd.to_vec(), cwd.to_path_buf()));
        if cmd.iter().any(|a| a == "--resume") {
            return Ok(CommandOutput {
                returncode: 1,
                stdout: String::new(),
                stderr: "unknown conversation".to_owned(),
            });
        }
        Ok(CommandOutput {
            returncode: 0,
            stdout: json!({
                "status": "SUCCESS",
                "conversation_id": "rolling-audit-42",
                "response": "1. Mini fridge at 0W.",
            })
            .to_string(),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let followup_dir = tmp.path().join("interactive-workspace");
    let inv = make_inv(tmp.path(), runner).with_followup_workspace_dir(&followup_dir);
    let verdict = ha_monitor::tier2::Tier2Verdict {
        alert: true,
        severity: Severity::Warning,
        fingerprint: "deep_audit_test".to_owned(),
        title: "Deep Audit: Mini Fridge 0W".to_owned(),
        summary: "Mini fridge at 0W for 22h.".to_owned(),
        message: "1. **Mini Fridge** drawing 0W while plug is on.".to_owned(),
        evidence: vec!["sensor.bedroom_2_mini_fridge_plug_power=0.0".to_owned()],
        suggested_baseline_note: String::new(),
        proposed_actions: vec![],
        raw_status: "SUCCESS".to_owned(),
        conversation_id: "raw-readonly-audit".to_owned(),
    };

    let (conv_id, response) = inv
        .post_audit_followup(&verdict, Some("stale-audit-id"), "gemini-4-neon-low")
        .await
        .unwrap();
    assert_eq!(conv_id, "rolling-audit-42");
    assert_eq!(response, "1. Mini fridge at 0W.");

    let calls_guard = calls.lock().unwrap();
    assert_eq!(calls_guard.len(), 2);
    assert_eq!(calls_guard[0].1, followup_dir);
    assert_eq!(calls_guard[1].1, followup_dir);
    assert!(calls_guard[0].0.iter().any(|a| a == "--resume"));
    assert!(calls_guard[0].0.iter().any(|a| a == "stale-audit-id"));
    assert!(!calls_guard[1].0.iter().any(|a| a == "--resume"));
    assert!(calls_guard[1].0.iter().any(|a| a == "--settings"));
    let p_idx = calls_guard[1].0.iter().position(|a| a == "-p").unwrap();
    let prompt = &calls_guard[1].0[p_idx + 1];
    assert!(prompt.contains("HA Deep Audit"));
    assert!(prompt.contains("Do NOT call any tools"));
    assert!(prompt.contains(&followup_dir.display().to_string()));
    assert!(prompt.contains(&tmp.path().join("home-baseline.md").display().to_string()));
    assert!(prompt.contains("sensor.bedroom_2_mini_fridge_plug_power=0.0"));
    drop(calls_guard);
}

#[test]
fn config_parses_followup_workspace_dir_and_home_default() {
    let default_env = HashMap::from([
        (
            "HA_BASE_URL".to_owned(),
            "https://ha.example.invalid".to_owned(),
        ),
        ("HOME".to_owned(), "/var/lib/antigravity/home".to_owned()),
    ]);
    let cfg = MonitorConfig::from_env_map(&default_env).unwrap();
    assert_eq!(
        cfg.followup_workspace_dir(),
        std::path::PathBuf::from("/var/lib/antigravity/home/workspace")
    );

    let explicit_env = HashMap::from([
        (
            "HA_BASE_URL".to_owned(),
            "https://ha.example.invalid".to_owned(),
        ),
        ("HOME".to_owned(), "/var/lib/antigravity/home".to_owned()),
        (
            "FOLLOWUP_WORKSPACE_DIR".to_owned(),
            "/srv/custom-workspace".to_owned(),
        ),
    ]);
    let cfg2 = MonitorConfig::from_env_map(&explicit_env).unwrap();
    assert_eq!(
        cfg2.followup_workspace_dir(),
        std::path::PathBuf::from("/srv/custom-workspace")
    );
}

#[tokio::test]
async fn archive_and_clean_conversation_copies_prunes_and_cleans() {
    let cleaned_cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cmds_clone = Arc::clone(&cleaned_cmds);
    let runner = FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
        cmds_clone.lock().unwrap().push(cmd.to_vec());
        Ok(CommandOutput {
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cid = "12345678-aaaa-bbbb-cccc-1234567890ab";
    let brain = root.join("brain");
    let log_file = brain
        .join(cid)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(log_file.parent().unwrap()).unwrap();
    fs::write(&log_file, "{\"step\": 0}\n").unwrap();

    let transcripts = root.join("transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let old1 = transcripts.join("20200101-000000-old1.jsonl");
    let old2 = transcripts.join("20200102-000000-old2.jsonl");
    let f1 = fs::File::create(&old1).unwrap();
    fs::write(&old1, "old1\n").unwrap();
    f1.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1000))
        .unwrap();
    let f2 = fs::File::create(&old2).unwrap();
    fs::write(&old2, "old2\n").unwrap();
    f2.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(2000))
        .unwrap();

    let saved = archive_and_clean_conversation(
        "agy",
        cid,
        "ct-clamp-4/test",
        &transcripts,
        Some(Path::new(&brain)),
        2,
        &runner,
    )
    .await
    .unwrap();
    assert!(saved.is_file());
    assert_eq!(fs::read_to_string(&saved).unwrap(), "{\"step\": 0}\n");
    assert!(!old1.exists());
    assert!(old2.exists());
    assert_eq!(
        *cleaned_cmds.lock().unwrap(),
        vec![vec!["agy", "conversations", "clean", "--yes", "--", cid]]
    );
}

#[tokio::test]
async fn invoke_and_baseline_review_clamp_oversized_prompts() {
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured);
    let runner = FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
        let idx = cmd.iter().position(|a| a == "-p").unwrap();
        cap_clone.lock().unwrap().push(cmd[idx + 1].clone());
        let stdout = if cmd.iter().any(|a| a == "--json-schema") {
            ok_envelope("audit_ok")
        } else {
            json!({"status": "SUCCESS", "conversation_id": "curator-1", "response": "Looks good."})
                .to_string()
        };
        Ok(CommandOutput {
            returncode: 0,
            stdout,
            stderr: String::new(),
        })
    });

    let huge = "72.5°F — ".repeat(16_000);
    assert!(huge.len() > 150_000);

    let tmp = tempdir().unwrap();
    let inv = make_inv(tmp.path(), runner);
    inv.run_deep_audit(&huge, &[], None).await.unwrap();
    inv.run_baseline_review(
        &huge,
        &["- `fp1`: example".to_owned()],
        None,
        "gemini-4-neon-low",
    )
    .await
    .unwrap();

    let cap = captured.lock().unwrap();
    assert_eq!(cap.len(), 2);
    assert!(cap[0].contains("never call ha_manage_*"));
    assert!(cap[0].len() <= MAX_ARGV_PROMPT_BYTES);
    assert!(cap[0].ends_with("[... prompt truncated to stay within OS argv size limit ...]"));
    assert!(cap[1].len() <= MAX_ARGV_PROMPT_BYTES);
    assert!(cap[1].contains("[... section truncated to fit OS argv size limit ...]"));
    assert!(cap[1].contains("## Staged suggested-baseline-notes.md\n- `fp1`: example"));
    drop(cap);
}

#[tokio::test]
async fn run_deep_audit_uses_audit_timeout_and_config_env_map() {
    let seen_cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_timeouts: Arc<Mutex<Vec<Duration>>> = Arc::new(Mutex::new(Vec::new()));
    let cmds_clone = Arc::clone(&seen_cmds);
    let to_clone = Arc::clone(&seen_timeouts);
    let runner = FnRunner(move |cmd: &[String], _cwd: &Path, timeout: Duration| {
        cmds_clone.lock().unwrap().push(cmd.to_vec());
        to_clone.lock().unwrap().push(timeout);
        Ok(CommandOutput {
            returncode: 0,
            stdout: ok_envelope("audit_ok"),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let inv = make_inv(tmp.path(), runner);
    let live_ctx = LiveAuditContext {
        ws_connected: true,
        entity_count: 42,
        context_summary: "Household: sebastian=home".to_owned(),
        active_clearances: vec!["CT 4 fridge cycle normal".to_owned()],
        valid_entities: std::collections::BTreeSet::new(),
    };
    inv.run_deep_audit("sample", &[], Some(&live_ctx))
        .await
        .unwrap();

    let cmds = seen_cmds.lock().unwrap();
    assert_eq!(cmds.len(), 1);
    let t_idx = cmds[0].iter().position(|a| a == "--print-timeout").unwrap();
    assert_eq!(cmds[0][t_idx + 1], "600s");
    assert_eq!(
        *seen_timeouts.lock().unwrap(),
        vec![Duration::from_secs(630)]
    );
    let p_idx = cmds[0].iter().position(|a| a == "-p").unwrap();
    assert!(cmds[0][p_idx + 1].contains("human-recognizable alias or load name"));
    assert!(cmds[0][p_idx + 1].contains("Live Daemon Snapshot"));
    assert!(cmds[0][p_idx + 1].contains("CT 4 fridge cycle normal"));
    drop(cmds);

    let mut base_env = HashMap::new();
    base_env.insert("HA_BASE_URL".to_owned(), "https://ha.invalid/".to_owned());
    let default_cfg = MonitorConfig::from_env_map(&base_env).unwrap();
    assert_eq!(default_cfg.audit_timeout, Duration::from_secs(600));
    assert_eq!(
        default_cfg.ha_base_url,
        Url::parse("https://ha.invalid/").unwrap()
    );
    assert_eq!(
        default_cfg.ha_websocket_url().unwrap(),
        Url::parse("wss://ha.invalid/api/websocket").unwrap()
    );

    base_env.insert("AUDIT_TIMEOUT_SECONDS".to_owned(), "720".to_owned());
    base_env.insert("JOURNAL_MAX_ROWS".to_owned(), "1024".to_owned());
    base_env.insert("MAX_SAVED_TRANSCRIPTS".to_owned(), "42".to_owned());
    let custom_cfg = MonitorConfig::from_env_map(&base_env).unwrap();
    assert_eq!(custom_cfg.audit_timeout, Duration::from_mins(12));
    assert_eq!(custom_cfg.journal_max_rows, 1024);
    assert_eq!(custom_cfg.max_saved_transcripts, 42);

    // Empty numeric environment variables fall back to defaults instead of failing envy parsing.
    let mut empty_num = HashMap::new();
    empty_num.insert("HA_BASE_URL".to_owned(), "https://ha.invalid".to_owned());
    empty_num.insert("AUDIT_TIMEOUT_SECONDS".to_owned(), "   ".to_owned());
    assert_eq!(
        MonitorConfig::from_env_map(&empty_num)
            .unwrap()
            .audit_timeout,
        Duration::from_mins(10)
    );

    assert!(matches!(
        MonitorConfig::from_env_map(&HashMap::new()).unwrap_err(),
        ConfigError::MissingHaBaseUrl
    ));

    let mut bad_scheme = HashMap::new();
    bad_scheme.insert("HA_BASE_URL".to_owned(), "ftp://ha.invalid".to_owned());
    assert!(matches!(
        MonitorConfig::from_env_map(&bad_scheme).unwrap_err(),
        ConfigError::UnsupportedScheme(_)
    ));

    for bad_dur in ["inf", "NaN", "-5", "0"] {
        let mut env = HashMap::new();
        env.insert("HA_BASE_URL".to_owned(), "https://ha.invalid".to_owned());
        env.insert("AUDIT_TIMEOUT_SECONDS".to_owned(), bad_dur.to_owned());
        assert!(
            matches!(
                MonitorConfig::from_env_map(&env).unwrap_err(),
                ConfigError::InvalidDuration {
                    key: "AUDIT_TIMEOUT_SECONDS",
                    ..
                }
            ),
            "expected InvalidDuration for {bad_dur}"
        );
    }
}

#[tokio::test]
async fn process_runner_times_out_and_kills_on_abort() {
    let tmp = tempdir().unwrap();
    let runner = ProcessRunner;
    let args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "echo hello; echo err >&2".to_owned(),
    ];
    let out = runner
        .run(&args, tmp.path(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out.returncode, 0);
    assert_eq!(out.stdout.trim(), "hello");
    assert_eq!(out.stderr.trim(), "err");

    // Timeout path kills child promptly instead of waiting for sleep.
    let slow_args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "exec sleep 30".to_owned(),
    ];
    let err = runner
        .run(&slow_args, tmp.path(), Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(matches!(err, Tier2Error::Timeout(_)));

    // Aborting the task drops the Child with kill_on_drop(true) and terminates it.
    let pid_file = tmp.path().join("child.pid");
    let abort_args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("echo $$ > {}; exec sleep 30", pid_file.display()),
    ];
    let dir = tmp.path().to_path_buf();
    let handle =
        tokio::spawn(async move { runner.run(&abort_args, &dir, Duration::from_secs(30)).await });
    for _ in 0..50 {
        if pid_file.is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    handle.abort();
    let _ = handle.await;
    let proc_path = Path::new("/proc").join(pid.to_string());
    let mut exited = false;
    for _ in 0..50 {
        if !proc_path.exists() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(exited, "child process {pid} was not killed on task abort");
}

#[tokio::test]
async fn process_runner_kills_grandchild_process_group_on_timeout_and_abort() {
    let tmp = tempdir().unwrap();
    let runner = ProcessRunner;

    // Timeout case: non-exec shell spawns a background sleep grandchild.
    let gc_timeout_pid_file = tmp.path().join("gc_timeout.pid");
    let timeout_args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!(
            "sleep 30 & echo $! > {}; wait",
            gc_timeout_pid_file.display()
        ),
    ];
    let err = runner
        .run(&timeout_args, tmp.path(), Duration::from_millis(250))
        .await
        .unwrap_err();
    assert!(matches!(err, Tier2Error::Timeout(_)));
    let gc_timeout_pid: u32 = fs::read_to_string(&gc_timeout_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut timeout_exited = false;
    for _ in 0..50 {
        if !Path::new("/proc").join(gc_timeout_pid.to_string()).exists() {
            timeout_exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        timeout_exited,
        "grandchild {gc_timeout_pid} survived timeout"
    );

    // Task abort case: dropping the future kills the whole process group.
    let gc_abort_pid_file = tmp.path().join("gc_abort.pid");
    let abort_args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("sleep 30 & echo $! > {}; wait", gc_abort_pid_file.display()),
    ];
    let dir = tmp.path().to_path_buf();
    let handle =
        tokio::spawn(async move { runner.run(&abort_args, &dir, Duration::from_secs(30)).await });
    for _ in 0..50 {
        if gc_abort_pid_file.is_file() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let gc_abort_pid: u32 = fs::read_to_string(&gc_abort_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    handle.abort();
    let _ = handle.await;
    let mut abort_exited = false;
    for _ in 0..50 {
        if !Path::new("/proc").join(gc_abort_pid.to_string()).exists() {
            abort_exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(abort_exited, "grandchild {gc_abort_pid} survived abort");
}

#[tokio::test]
async fn conversation_id_validation_prompt_clamping_verdict_coercion_and_config_guards() {
    use ha_monitor::tier2::is_valid_conversation_id;

    for bad in ["", "../escape", "/etc/passwd", "--flag", "a b", "a/b"] {
        assert!(!is_valid_conversation_id(bad), "should reject {bad:?}");
    }
    assert!(is_valid_conversation_id(
        "12345678-aaaa-bbbb-cccc-1234567890ab"
    ));

    let tmp = tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let calls_clone = Arc::clone(&calls);
    let runner = FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
        calls_clone.lock().unwrap().push(cmd.to_vec());
        Ok(CommandOutput {
            returncode: 1,
            stdout: String::new(),
            stderr: "quota exceeded".to_owned(),
        })
    });
    assert!(
        archive_and_clean_conversation(
            "agy",
            "../escape",
            "fp",
            tmp.path().join("transcripts"),
            Some(tmp.path()),
            2,
            &runner,
        )
        .await
        .is_none()
    );
    assert!(calls.lock().unwrap().is_empty());

    // Guarded --resume fallback does NOT retry on quota/auth errors.
    let inv = make_inv(tmp.path(), runner);
    let err = inv
        .run_baseline_review("# Base", &["- `fp`: note".to_owned()], Some("cur-1"), "m")
        .await
        .unwrap_err();
    assert!(matches!(err, Tier2Error::AgyFailed(_)));
    assert_eq!(calls.lock().unwrap().len(), 1);

    // Oversized staged notes fail instead of silently truncating notes away.
    let huge_notes = vec!["- `fp`: ".to_owned() + &"x".repeat(MAX_ARGV_PROMPT_BYTES)];
    assert!(
        inv.run_baseline_review("# Base", &huge_notes, None, "m")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn prompt_clamping_verdict_coercion_and_config_guards() {
    let tmp = tempdir().unwrap();

    // investigate_escalation preserves episode events even when context_summary is huge.
    let captured_prompt = Arc::new(Mutex::new(String::new()));
    let cap_clone = Arc::clone(&captured_prompt);
    let ok_runner = FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
        let idx = cmd.iter().position(|a| a == "-p").unwrap();
        cap_clone.lock().unwrap().clone_from(&cmd[idx + 1]);
        Ok(CommandOutput {
            returncode: 0,
            stdout: ok_envelope("fp_ok"),
            stderr: String::new(),
        })
    });
    let ok_inv = make_inv(tmp.path(), ok_runner);
    let huge_ctx = "context ".repeat(20_000);
    let ev = SemanticEvent {
        timestamp: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        entity_id: "lock.front_door".to_owned(),
        friendly_name: "Front Door".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("locked".to_owned()),
        new_state: "unlocked".to_owned(),
        detail: "locked -> unlocked".to_owned(),
        urgent: true,
        aliases: vec![],
    };
    ok_inv
        .investigate_escalation(
            &[ev],
            &huge_ctx,
            &Tier1Verdict {
                action: Tier1Action::Escalate,
                reason: "Unexpected unlock".to_owned(),
                note: "Check".to_owned(),
                entities_of_interest: vec!["lock.front_door".to_owned()],
                raw_content: String::new(),
            },
            &["old episode".to_owned()],
        )
        .await
        .unwrap();
    let seen_prompt = captured_prompt.lock().unwrap();
    assert!(seen_prompt.len() <= MAX_ARGV_PROMPT_BYTES);
    assert!(seen_prompt.contains("## Episode Events"));
    assert!(seen_prompt.contains("lock.front_door"));
    drop(seen_prompt);
}

#[test]
fn verdict_coercion_and_config_guards() {
    // Verdict coercion: string "true", missing alert, Severity::None promotion, unique fallback fp.
    let coerced = parse_agy_output(
        &json!({
            "status": "SUCCESS",
            "structured_output": {
                "alert": "true",
                "severity": "none",
                "title": "Anomaly A",
                "message": "Details A",
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(coerced.alert);
    assert_eq!(coerced.severity, Severity::Info);
    assert!(coerced.fingerprint.starts_with("unlabeled_"));

    let coerced_b = parse_agy_output(
        &json!({
            "status": "SUCCESS",
            "structured_output": {
                "alert": true,
                "severity": "warning",
                "title": "Anomaly B",
                "message": "Details B",
            }
        })
        .to_string(),
    )
    .unwrap();
    assert_ne!(coerced.fingerprint, coerced_b.fingerprint);

    assert!(
        parse_agy_output(
            &json!({"status": "SUCCESS", "structured_output": {"severity": "warning"}}).to_string()
        )
        .is_err()
    );

    // Config rejects 0 counts, quiet > max, and leaves global_mcp_config_file empty without HOME.
    let base = HashMap::from([("HA_BASE_URL".to_owned(), "https://ha.invalid".to_owned())]);
    assert!(
        MonitorConfig::from_env_map(&base)
            .unwrap()
            .global_mcp_config_file
            .as_os_str()
            .is_empty()
    );
    for (k, v) in [("JOURNAL_MAX_ROWS", "0"), ("MAX_SAVED_TRANSCRIPTS", "0")] {
        let mut env = base.clone();
        env.insert(k.to_owned(), v.to_owned());
        assert!(matches!(
            MonitorConfig::from_env_map(&env).unwrap_err(),
            ConfigError::InvalidCount { .. }
        ));
    }
    let mut bad_order = base;
    bad_order.insert("EPISODE_QUIET_SECONDS".to_owned(), "60".to_owned());
    bad_order.insert("EPISODE_MAX_SECONDS".to_owned(), "30".to_owned());
    assert!(matches!(
        MonitorConfig::from_env_map(&bad_order).unwrap_err(),
        ConfigError::InvalidDurationOrder { .. }
    ));
}

#[tokio::test]
async fn agy_project_env_parsing_and_flag_propagation() {
    let mut env = HashMap::from([("HA_BASE_URL".to_owned(), "https://ha.invalid".to_owned())]);
    assert_eq!(MonitorConfig::from_env_map(&env).unwrap().agy_project, None);

    env.insert("AGY_PROJECT".to_owned(), "  workspace  ".to_owned());
    let cfg = MonitorConfig::from_env_map(&env).unwrap();
    assert_eq!(cfg.agy_project.as_deref(), Some("workspace"));

    for empty in ["", "   "] {
        env.insert("AGY_PROJECT".to_owned(), empty.to_owned());
        assert_eq!(MonitorConfig::from_env_map(&env).unwrap().agy_project, None);
    }

    let tmp = tempdir().unwrap();
    let seen_cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_cmds);
    let make_runner = |cmds: Arc<Mutex<Vec<Vec<String>>>>| {
        FnRunner(move |cmd: &[String], _cwd: &Path, _timeout: Duration| {
            cmds.lock().unwrap().push(cmd.to_vec());
            let stdout = if cmd.iter().any(|a| a == "--json-schema") {
                ok_envelope("proj_ok")
            } else {
                json!({"status": "SUCCESS", "conversation_id": "cur-1", "response": "ok"})
                    .to_string()
            };
            Ok(CommandOutput {
                returncode: 0,
                stdout,
                stderr: String::new(),
            })
        })
    };

    let mut cfg_with_project =
        MonitorConfig::with_defaults(Url::parse("https://ha.invalid").unwrap(), tmp.path());
    cfg_with_project.agy_project = Some("workspace".to_owned());
    let inv_proj =
        Tier2Investigator::from_config(&cfg_with_project).with_runner(make_runner(seen_clone));

    let tier1 = Tier1Verdict {
        action: Tier1Action::Escalate,
        reason: "Check".to_owned(),
        note: "Test".to_owned(),
        entities_of_interest: vec![],
        raw_content: String::new(),
    };
    inv_proj
        .investigate_escalation(&[], "snap", &tier1, &[])
        .await
        .unwrap();
    inv_proj.run_deep_audit("excerpt", &[], None).await.unwrap();
    inv_proj
        .run_baseline_review(
            "# Baseline",
            &["- `a`: b".to_owned()],
            None,
            "gemini-4-neon-low",
        )
        .await
        .unwrap();

    {
        let cmds = seen_cmds.lock().unwrap();
        assert_eq!(cmds.len(), 3);
        for cmd in cmds.iter() {
            let p_idx = cmd.iter().position(|a| a == "--project").unwrap();
            assert_eq!(cmd[p_idx + 1], "workspace");
        }
    }

    let no_proj_cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cfg_no_project =
        MonitorConfig::with_defaults(Url::parse("https://ha.invalid").unwrap(), tmp.path());
    let inv_default = Tier2Investigator::from_config(&cfg_no_project)
        .with_runner(make_runner(Arc::clone(&no_proj_cmds)));
    inv_default
        .investigate_escalation(&[], "snap", &tier1, &[])
        .await
        .unwrap();
    inv_default
        .run_deep_audit("excerpt", &[], None)
        .await
        .unwrap();
    inv_default
        .run_baseline_review(
            "# Baseline",
            &["- `a`: b".to_owned()],
            None,
            "gemini-4-neon-low",
        )
        .await
        .unwrap();

    let default_cmds = no_proj_cmds.lock().unwrap();
    assert_eq!(default_cmds.len(), 3);
    for cmd in default_cmds.iter() {
        assert!(!cmd.iter().any(|a| a == "--project"));
    }
}
