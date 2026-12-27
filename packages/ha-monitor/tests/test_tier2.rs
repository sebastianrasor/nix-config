//! Integration tests for `Tier2Investigator`, MCP config derivation, and `MonitorConfig`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use ha_monitor::Severity;
use ha_monitor::config::{ConfigError, MonitorConfig};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::ops::LiveAuditContext;
use ha_monitor::tier1::{Tier1Action, Tier1Verdict};
use ha_monitor::tier2::{
    CommandOutput, CommandRunFn, EAGER_MCP_TOOLS, MAX_ARGV_PROMPT_BYTES, READONLY_MCP_TOOLS,
    Tier2Error, Tier2Investigator, archive_and_clean_conversation, default_run_subprocess,
    parse_agy_output, sync_readonly_mcp_config,
};
use serde_json::{Value, json};
use tempfile::tempdir;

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
    assert_eq!(verdict.proposed_actions.len(), 1);
    assert_eq!(verdict.proposed_actions[0].service, "lock.lock");
    assert_eq!(verdict.proposed_actions[0].entity_id, "lock.back_door");

    let captured_cmd: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured_cmd);
    let env_clone = envelope;
    let run_fn: CommandRunFn = Arc::new(move |cmd, _cwd, _timeout| {
        cap_clone.lock().unwrap().extend(cmd.iter().cloned());
        Ok(CommandOutput {
            returncode: 0,
            stdout: env_clone.clone(),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let inv = Tier2Investigator::new(
        "agy",
        tmp.path(),
        tmp.path().join("monitor-settings.json"),
        tmp.path().join("verdict-schema.json"),
    )
    .with_run_fn(run_fn);
    let result = inv
        .investigate_escalation(
            &[SemanticEvent {
                timestamp: 1_700_000_000.0,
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
async fn run_baseline_review_resumes_and_falls_back() {
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_clone = Arc::clone(&calls);
    let run_fn: CommandRunFn = Arc::new(move |cmd, _cwd, _timeout| {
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
    let inv = Tier2Investigator::new(
        "agy",
        tmp.path(),
        tmp.path().join("monitor-settings.json"),
        tmp.path().join("verdict-schema.json"),
    )
    .with_run_fn(run_fn);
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
    drop(calls_guard);
}

#[tokio::test]
async fn archive_and_clean_conversation_copies_prunes_and_cleans() {
    let cleaned_cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cmds_clone = Arc::clone(&cleaned_cmds);
    let run_fn: CommandRunFn = Arc::new(move |cmd, _cwd, _timeout| {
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
        Some(&run_fn),
    )
    .await
    .unwrap();
    assert!(saved.is_file());
    assert_eq!(fs::read_to_string(&saved).unwrap(), "{\"step\": 0}\n");
    assert!(!old1.exists());
    assert!(old2.exists());
    assert_eq!(
        *cleaned_cmds.lock().unwrap(),
        vec![vec!["agy", "conversations", "clean", "--yes", cid]]
    );
}

#[tokio::test]
async fn invoke_and_baseline_review_clamp_oversized_prompts() {
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured);
    let run_fn: CommandRunFn = Arc::new(move |cmd, _cwd, _timeout| {
        let idx = cmd.iter().position(|a| a == "-p").unwrap();
        cap_clone.lock().unwrap().push(cmd[idx + 1].clone());
        let payload = if cmd.iter().any(|a| a == "--json-schema") {
            json!({
                "status": "SUCCESS",
                "structured_output": {
                    "alert": false,
                    "severity": "none",
                    "fingerprint": "audit_ok",
                    "title": "OK",
                    "message": "No issues.",
                    "evidence": [],
                    "suggested_baseline_note": "",
                    "proposed_actions": [],
                },
            })
        } else {
            json!({
                "status": "SUCCESS",
                "conversation_id": "curator-1",
                "response": "Looks good.",
            })
        };
        Ok(CommandOutput {
            returncode: 0,
            stdout: payload.to_string(),
            stderr: String::new(),
        })
    });

    let huge = "72.5°F — ".repeat(16_000);
    assert!(huge.len() > 150_000);

    let tmp = tempdir().unwrap();
    let inv = Tier2Investigator::new(
        "agy",
        tmp.path(),
        tmp.path().join("monitor-settings.json"),
        tmp.path().join("verdict-schema.json"),
    )
    .with_run_fn(run_fn);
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
    for prompt_arg in cap.iter() {
        assert!(prompt_arg.len() <= MAX_ARGV_PROMPT_BYTES);
        assert!(
            prompt_arg.ends_with("[... prompt truncated to stay within OS argv size limit ...]")
        );
    }
}

#[tokio::test]
async fn run_deep_audit_uses_audit_timeout_and_config_env_map() {
    let seen_cmds: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_timeouts: Arc<Mutex<Vec<Duration>>> = Arc::new(Mutex::new(Vec::new()));
    let cmds_clone = Arc::clone(&seen_cmds);
    let to_clone = Arc::clone(&seen_timeouts);
    let run_fn: CommandRunFn = Arc::new(move |cmd, _cwd, timeout| {
        cmds_clone.lock().unwrap().push(cmd.to_vec());
        to_clone.lock().unwrap().push(timeout);
        Ok(CommandOutput {
            returncode: 0,
            stdout: json!({
                "status": "SUCCESS",
                "structured_output": {
                    "alert": false,
                    "severity": "none",
                    "fingerprint": "audit_ok",
                    "title": "OK",
                    "message": "All clean.",
                    "evidence": [],
                    "suggested_baseline_note": "",
                    "proposed_actions": [],
                },
            })
            .to_string(),
            stderr: String::new(),
        })
    });

    let tmp = tempdir().unwrap();
    let inv = Tier2Investigator::new(
        "agy",
        tmp.path(),
        tmp.path().join("monitor-settings.json"),
        tmp.path().join("verdict-schema.json"),
    )
    .with_run_fn(run_fn);
    let live_ctx = LiveAuditContext {
        ws_connected: true,
        entity_count: 42,
        context_summary: "Household: sebastian=home".to_owned(),
        active_clearances: vec!["CT 4 fridge cycle normal".to_owned()],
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
    assert_eq!(default_cfg.ha_base_url, "https://ha.invalid");
    assert_eq!(
        default_cfg.ha_websocket_url().unwrap(),
        "wss://ha.invalid/api/websocket"
    );

    base_env.insert("AUDIT_TIMEOUT_SECONDS".to_owned(), "720".to_owned());
    base_env.insert("JOURNAL_MAX_BYTES".to_owned(), "1024".to_owned());
    base_env.insert("MAX_SAVED_TRANSCRIPTS".to_owned(), "42".to_owned());
    let custom_cfg = MonitorConfig::from_env_map(&base_env).unwrap();
    assert_eq!(custom_cfg.audit_timeout, Duration::from_mins(12));
    assert_eq!(custom_cfg.journal_max_bytes, 1024);
    assert_eq!(custom_cfg.max_saved_transcripts, 42);

    assert_eq!(
        MonitorConfig::from_env_map(&HashMap::new()).unwrap_err(),
        ConfigError::MissingHaBaseUrl
    );
    let mut bad_scheme = HashMap::new();
    bad_scheme.insert("HA_BASE_URL".to_owned(), "ftp://ha.invalid".to_owned());
    assert!(matches!(
        MonitorConfig::from_env_map(&bad_scheme)
            .unwrap()
            .ha_websocket_url(),
        Err(ConfigError::UnsupportedScheme(_))
    ));
}

#[tokio::test]
async fn default_run_subprocess_times_out_and_kills_on_abort() {
    let tmp = tempdir().unwrap();
    let args = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "echo hello; echo err >&2".to_owned(),
    ];
    let out = default_run_subprocess(&args, tmp.path(), Duration::from_secs(5))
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
    let err = default_run_subprocess(&slow_args, tmp.path(), Duration::from_millis(100))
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
    let handle = tokio::spawn(async move {
        default_run_subprocess(&abort_args, &dir, Duration::from_secs(30)).await
    });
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
