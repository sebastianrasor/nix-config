//! Integration tests for `Tier1Watcher`.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::tier1::{
    SYSTEM_PROMPT_HEADER, Tier1Action, Tier1Watcher, format_aliases, format_episode,
    tier1_json_schema,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn payload_and_baseline_caching_and_verdict_parsing() {
    let tmp = tempdir().unwrap();
    let baseline = tmp.path().join("home-baseline.md");
    fs::write(&baseline, "Desk cover stays open normally.").unwrap();

    let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured);
    let watcher = Tier1Watcher::with_post_fn(
        "http://172.30.0.1:11435/",
        &baseline,
        Duration::from_secs(60),
        move |url, payload, _timeout| {
            cap_clone
                .lock()
                .unwrap()
                .push((url.to_owned(), payload.clone()));
            Ok(json!({
                "choices": [
                    {
                        "message": {
                            "content": json!({
                                "action": "escalate",
                                "reason": "Back door unlocked while asleep",
                                "note": "Check lock history",
                                "entities_of_interest": ["lock.back_door"],
                            }).to_string()
                        }
                    }
                ]
            }))
        },
    );

    let ev = SemanticEvent {
        timestamp: 1_700_000_000.0,
        entity_id: "lock.back_door".to_owned(),
        friendly_name: "Back Door Lock".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("locked".to_owned()),
        new_state: "unlocked".to_owned(),
        detail: "locked -> unlocked".to_owned(),
        urgent: true,
        aliases: vec![],
    };
    let verdict = watcher
        .evaluate(
            &[ev],
            "sleep_state=Asleep",
            &["[ignore] quiet".to_owned()],
            &[],
            &["CT Clamp 4 is normal kitchen cooking.".to_owned()],
        )
        .await
        .unwrap();
    assert_eq!(verdict.action, Tier1Action::Escalate);
    assert_eq!(verdict.entities_of_interest, vec!["lock.back_door"]);

    let cap = captured.lock().unwrap();
    assert_eq!(cap[0].0, "http://172.30.0.1:11435/v1/chat/completions");
    let sys_msg = cap[0].1["messages"][0]["content"].as_str().unwrap();
    let user_msg = cap[0].1["messages"][1]["content"].as_str().unwrap();
    assert!(sys_msg.contains("Desk cover stays open normally."));
    assert!(user_msg.contains("CT Clamp 4 is normal kitchen cooking."));
    assert_eq!(
        cap[0].1["chat_template_kwargs"],
        json!({"enable_thinking": true})
    );
    assert_eq!(cap[0].1["max_tokens"], json!(768));
    assert_eq!(cap[0].1["reasoning_budget_tokens"], json!(256));
    assert!(cap[0].1.get("temperature").is_none());
    drop(cap);
}

#[tokio::test]
async fn real_http_post_to_localhost_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let _ = socket.read(&mut buf).await.unwrap();
        let body = json!({
            "choices": [{
                "message": {
                    "content": json!({
                        "reason": "Routine cycle.",
                        "action": "ignore",
                        "note": "ok",
                        "entities_of_interest": []
                    }).to_string()
                }
            }]
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
    });

    let tmp = tempdir().unwrap();
    let watcher = Tier1Watcher::new(
        &format!("http://{addr}"),
        tmp.path().join("missing.md"),
        Duration::from_secs(5),
    )
    .unwrap();
    let verdict = watcher
        .evaluate(&[], "sleep_state=Awake", &[], &[], &[])
        .await
        .unwrap();
    assert_eq!(verdict.action, Tier1Action::Ignore);
    assert_eq!(verdict.reason, "Routine cycle.");
    server.await.unwrap();
}

#[test]
fn malformed_json_falls_back_to_log_watch() {
    let tmp = tempdir().unwrap();
    let watcher = Tier1Watcher::new(
        "http://127.0.0.1:11435",
        tmp.path().join("missing.md"),
        Duration::from_secs(60),
    )
    .unwrap();
    let verdict = watcher.parse_response(&json!({
        "choices": [{"message": {"content": "not valid json"}}]
    }));
    assert_eq!(verdict.action, Tier1Action::LogWatch);
}

#[test]
fn extract_json_strips_thinking_blocks() {
    let tmp = tempdir().unwrap();
    let watcher = Tier1Watcher::new(
        "http://127.0.0.1:11435",
        tmp.path().join("missing.md"),
        Duration::from_secs(60),
    )
    .unwrap();
    let payload_json = json!({
        "reason": "Compressor started normally.",
        "action": "ignore",
        "note": "Normal fridge cycle.",
        "entities_of_interest": ["sensor.garage_power_monitor_ct_clamp_4_power"],
    })
    .to_string();

    for wrapped in [
        format!(
            "<|channel>thought\nLet's compare {{braces}} carefully.\n<channel|>\n{payload_json}"
        ),
        format!("<think>\nQuick check of fridge cycle.\n</think>\n```json\n{payload_json}\n```"),
    ] {
        let verdict = watcher.parse_response(&json!({
            "choices": [{"message": {"content": wrapped}}]
        }));
        assert_eq!(verdict.action, Tier1Action::Ignore);
        assert_eq!(verdict.reason, "Compressor started normally.");
        assert_eq!(
            verdict.entities_of_interest,
            vec!["sensor.garage_power_monitor_ct_clamp_4_power"]
        );
    }
}

#[test]
fn schema_order_and_causal_prompt() {
    let schema = tier1_json_schema();
    let prop_keys: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let req_keys: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        prop_keys,
        vec!["reason", "action", "note", "entities_of_interest"]
    );
    assert_eq!(
        req_keys,
        vec!["reason", "action", "note", "entities_of_interest"]
    );
    assert_eq!(
        schema["properties"]["entities_of_interest"]["maxItems"],
        json!(8)
    );
    assert!(SYSTEM_PROMPT_HEADER.contains("stopped_heating"));
    assert!(SYSTEM_PROMPT_HEADER.to_lowercase().contains("autonomous"));
    assert!(SYSTEM_PROMPT_HEADER.to_lowercase().contains("human-driven"));
    assert!(!SYSTEM_PROMPT_HEADER.contains("24/7"));
}

#[test]
fn format_aliases_and_episode_lines() {
    assert_eq!(
        format_aliases(
            "Power Monitor CT Clamp 1 Power",
            &[
                "Laundry Room Washer GFCI Power".to_owned(),
                "Washer GFCI Power".to_owned(),
                "Breaker 23 Power".to_owned(),
            ],
            120,
        ),
        "Laundry Room Washer GFCI; Breaker 23"
    );
    assert_eq!(
        format_aliases(
            "Power Monitor CT Clamp 5 Power",
            &[
                "Back Porch, Bedroom 2, Bedroom 3, Bathroom 2, Hallway 2, Kitchen, Living Room Lights Power".to_owned(),
                "Back Porch, Bedroom 2, Nook, Kitchen, Living Room, Hall, Hall Bath, Bedroom 3 Lights Power".to_owned(),
                "Breaker 27 Power".to_owned(),
            ],
            120,
        ),
        "Back Porch, Bedroom 2, Bedroom 3, Bathroom 2, Hallway 2, Kitchen, Living Room Lights; Breaker 27"
    );

    let events = vec![
        SemanticEvent {
            timestamp: 1_700_000_000.0,
            entity_id: "sensor.garage_power_monitor_ct_clamp_1_power".to_owned(),
            friendly_name: "Power Monitor CT Clamp 1 Power".to_owned(),
            kind: EventKind::StateChange,
            old_state: Some("6.5".to_owned()),
            new_state: "520".to_owned(),
            detail: "6.5W -> 520W".to_owned(),
            urgent: false,
            aliases: vec![
                "Laundry Room Washer GFCI Power".to_owned(),
                "Washer GFCI Power".to_owned(),
                "Breaker 23 Power".to_owned(),
            ],
        },
        SemanticEvent {
            timestamp: 1_700_000_001.0,
            entity_id: "lock.back_door".to_owned(),
            friendly_name: "Back Door Lock".to_owned(),
            kind: EventKind::DwellExceeded,
            old_state: Some("unlocked".to_owned()),
            new_state: "unlocked".to_owned(),
            detail: "unlocked for 15 min".to_owned(),
            urgent: false,
            aliases: vec![],
        },
        SemanticEvent {
            timestamp: 1_700_000_002.0,
            entity_id: "sensor.garage_power_monitor_ct_clamp_1_power".to_owned(),
            friendly_name: "Power Monitor CT Clamp 1 Power".to_owned(),
            kind: EventKind::SensorFlatlined,
            old_state: Some("6.5".to_owned()),
            new_state: "6.5".to_owned(),
            detail: "unchanged".to_owned(),
            urgent: false,
            aliases: vec![
                "Laundry Room Washer GFCI Power".to_owned(),
                "Breaker 23 Power".to_owned(),
            ],
        },
    ];
    let formatted_str = format_episode(&events);
    let formatted: Vec<&str> = formatted_str.lines().collect();
    assert!(formatted[0].contains(
        "Power Monitor CT Clamp 1 Power [aka: Laundry Room Washer GFCI; Breaker 23] (sensor.garage_power_monitor_ct_clamp_1_power): 6.5W -> 520W"
    ));
    assert!(!formatted[1].contains("[aka:"));
    assert!(
        formatted[1]
            .contains("[dwell_exceeded] Back Door Lock (lock.back_door): unlocked for 15 min")
    );
    assert!(formatted[2].contains(
        "[sensor_flatlined] Power Monitor CT Clamp 1 Power [aka: Laundry Room Washer GFCI; Breaker 23] (sensor.garage_power_monitor_ct_clamp_1_power): unchanged"
    ));
}
