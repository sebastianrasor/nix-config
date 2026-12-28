//! Integration tests for `Tier1Watcher`.

use std::fs;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::tier1::{
    SYSTEM_PROMPT_HEADER, Tier1Action, Tier1Watcher, format_aliases, format_episode,
    parse_response, tier1_json_schema,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

#[tokio::test]
async fn payload_and_baseline_caching_and_verdict_parsing() {
    let tmp = tempdir().unwrap();
    let baseline = tmp.path().join("home-baseline.md");
    fs::write(&baseline, "Desk cover stays open normally.").unwrap();

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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
        })))
        .mount(&server)
        .await;

    let base_url = Url::parse(&format!("{}/", server.uri())).unwrap();
    let watcher = Tier1Watcher::new(&base_url, &baseline, Duration::from_secs(60)).unwrap();

    let ev = SemanticEvent {
        timestamp: ts(1_700_000_000),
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

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].url.path(), "/v1/chat/completions");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let sys_msg = body["messages"][0]["content"].as_str().unwrap();
    let user_msg = body["messages"][1]["content"].as_str().unwrap();
    assert!(sys_msg.contains("Desk cover stays open normally."));
    assert!(user_msg.contains("CT Clamp 4 is normal kitchen cooking."));
    assert_eq!(
        body["chat_template_kwargs"],
        json!({"enable_thinking": true})
    );
    assert_eq!(body["max_tokens"], json!(768));
    assert_eq!(body["reasoning_budget_tokens"], json!(256));
    assert!(body.get("temperature").is_none());

    // Cached baseline returns the same content asynchronously.
    assert_eq!(
        watcher.load_baseline().await,
        "Desk cover stays open normally."
    );
    let payload = watcher
        .build_payload(&[], "sleep_state=Awake", &[], &[], &[])
        .await;
    assert!(
        payload.messages[0]
            .content
            .contains("Desk cover stays open normally.")
    );
}

#[tokio::test]
async fn real_http_post_to_mock_server() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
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
        })))
        .mount(&server)
        .await;

    let tmp = tempdir().unwrap();
    let base_url = Url::parse(&server.uri()).unwrap();
    let watcher = Tier1Watcher::new(
        &base_url,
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
}

#[test]
fn malformed_json_falls_back_to_log_watch() {
    let verdict = parse_response(&json!({
        "choices": [{"message": {"content": "not valid json"}}]
    }));
    assert_eq!(verdict.action, Tier1Action::LogWatch);
}

#[test]
fn extract_json_strips_thinking_blocks() {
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
        let verdict = parse_response(&json!({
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
    // Raw JSON schema keeps field declaration order without `preserve_order`.
    let raw = serde_json::to_string(schema).unwrap();
    let i_reason = raw.find("\"reason\":{").unwrap();
    let i_action = raw.find("\"action\":{").unwrap();
    let i_note = raw.find("\"note\":{").unwrap();
    let i_eoi = raw.find("\"entities_of_interest\":{").unwrap();
    assert!(i_reason < i_action);
    assert!(i_action < i_note);
    assert!(i_note < i_eoi);
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        parsed["required"],
        json!(["reason", "action", "note", "entities_of_interest"])
    );
    assert_eq!(
        parsed["properties"]["entities_of_interest"]["maxItems"],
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
            timestamp: ts(1_700_000_000),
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
            timestamp: ts(1_700_000_001),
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
            timestamp: ts(1_700_000_002),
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

#[tokio::test]
async fn load_baseline_resets_on_delete_and_missing_action_reports_reason() {
    let tmp = tempdir().unwrap();
    let baseline = tmp.path().join("home-baseline.md");
    fs::write(&baseline, "Initial baseline rule.").unwrap();
    let watcher = Tier1Watcher::new(
        &Url::parse("http://127.0.0.1:11435").unwrap(),
        &baseline,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(watcher.load_baseline().await, "Initial baseline rule.");
    fs::remove_file(&baseline).unwrap();
    assert_eq!(
        watcher.load_baseline().await,
        "(No home baseline file found yet.)"
    );

    let missing_action = parse_response(&json!({
        "choices": [{"message": {"content": json!({"reason": "no action key"}).to_string()}}]
    }));
    assert_eq!(missing_action.action, Tier1Action::LogWatch);
    assert!(missing_action.reason.contains("missing 'action'"));

    let unclosed_think = parse_response(&json!({
        "choices": [{"message": {"content": "<think>truncated thought without close"}}]
    }));
    assert_eq!(unclosed_think.action, Tier1Action::LogWatch);
}
