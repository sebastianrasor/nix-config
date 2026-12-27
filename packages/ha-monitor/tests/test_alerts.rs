//! Integration tests for `AlertManager`, `BenignClearanceTracker`, and notification actions.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};

use ha_monitor::alerts::{
    AlertManager, BenignClearanceTracker, DEFAULT_AUDIT_JOURNAL_MAX_BYTES,
    build_notification_actions,
};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::tier2::{ProposedAction, Tier2Verdict};
use regex::Regex;
use serde_json::{Value, json};
use tempfile::tempdir;

#[allow(clippy::too_many_arguments)]
fn make_verdict(
    alert: bool,
    severity: &str,
    fingerprint: &str,
    title: &str,
    message: &str,
    evidence: Vec<&str>,
    suggested_baseline_note: &str,
    proposed_actions: Vec<ProposedAction>,
) -> Tier2Verdict {
    Tier2Verdict {
        alert,
        severity: severity.to_owned(),
        fingerprint: fingerprint.to_owned(),
        title: title.to_owned(),
        message: message.to_owned(),
        evidence: evidence.into_iter().map(str::to_owned).collect(),
        suggested_baseline_note: suggested_baseline_note.to_owned(),
        proposed_actions,
        raw_status: "SUCCESS".to_owned(),
        conversation_id: String::new(),
    }
}

#[tokio::test]
async fn cooldown_escalation_and_baseline_note_dedup() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let webhook = root.join("notify-webhook-url");
    fs::write(&webhook, "https://ha.invalid/api/webhook/test\n").unwrap();

    let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_clone = Arc::clone(&sent);
    let mgr = AlertManager::new(
        root.join("state.json"),
        root.join("journal.jsonl"),
        root.join("notes.md"),
        &webhook,
        None,
        3600.0,
        5 * 1024 * 1024,
    )
    .with_post_fn(Arc::new(move |url, payload, _timeout| {
        sent_clone
            .lock()
            .unwrap()
            .push((url.to_owned(), payload.clone()));
        Ok(200)
    }));

    let warn = make_verdict(
        true,
        "warning",
        "rack_warm",
        "Rack warm",
        "Closet 1 elevated",
        vec!["temp=88F"],
        "Closet 1 hits 88F during backups",
        vec![],
    );
    assert!(mgr.dispatch(&warn, 1000.0, None).await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 1);
    // Duplicate within cooldown suppressed.
    assert!(!mgr.dispatch(&warn, 1500.0, None).await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 1);
    // Escalation to critical bypasses cooldown.
    let crit = make_verdict(
        true,
        "critical",
        "rack_warm",
        "Rack overheating",
        "Closet 1 at 96F",
        vec!["temp=96F"],
        "Closet 1 hits 88F during backups",
        vec![],
    );
    assert!(mgr.dispatch(&crit, 1600.0, None).await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 2);
    // After cooldown expires, dispatches again.
    assert!(mgr.dispatch(&crit, 6000.0, None).await.unwrap());
    assert_eq!(sent.lock().unwrap().len(), 3);

    let notes_text = fs::read_to_string(root.join("notes.md")).unwrap();
    assert_eq!(
        notes_text
            .matches("Closet 1 hits 88F during backups")
            .count(),
        1
    );
}

#[test]
fn journal_rotation() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mgr = AlertManager::new(
        root.join("state.json"),
        root.join("journal.jsonl"),
        root.join("notes.md"),
        root.join("missing"),
        None,
        21_600.0,
        50,
    );
    mgr.append_journal(&json!({"msg": "x".repeat(60)}));
    mgr.append_journal(&json!({"msg": "y"}));
    assert!(root.join("journal.jsonl.1").is_file());
    assert!(mgr.read_recent_journal(80).contains("\"y\""));
}

#[tokio::test]
async fn dynamic_actions_validation_and_learn_baseline() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let webhook = root.join("notify-webhook-url");
    fs::write(&webhook, "https://ha.invalid/api/webhook/test\n").unwrap();
    let baseline = root.join("home-baseline.md");
    fs::write(&baseline, "# Home Baseline\n\n- Initial rule\n").unwrap();

    let sent: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_clone = Arc::clone(&sent);
    let mgr = AlertManager::new(
        root.join("state.json"),
        root.join("journal.jsonl"),
        root.join("notes.md"),
        &webhook,
        Some(baseline.clone()),
        21_600.0,
        5 * 1024 * 1024,
    )
    .with_action_ttl(1800.0)
    .with_post_fn(Arc::new(move |_url, payload, _timeout| {
        sent_clone.lock().unwrap().push(payload.clone());
        Ok(200)
    }));

    let verdict = make_verdict(
        true,
        "warning",
        "garage_left_open",
        "Garage left open",
        "Garage door open for 25 minutes while asleep.",
        vec!["cover.garage_door=open"],
        "Garage door open briefly around 22:00 is normal.",
        vec![
            ProposedAction {
                title: "Close Garage Door".to_owned(),
                service: "cover.close_cover".to_owned(),
                entity_id: "cover.garage_door".to_owned(),
            },
            ProposedAction {
                title: "Unlock Front Door".to_owned(),
                service: "lock.unlock".to_owned(),
                entity_id: "lock.front_door".to_owned(),
            },
            ProposedAction {
                title: "Wrong Domain".to_owned(),
                service: "cover.close_cover".to_owned(),
                entity_id: "light.garage".to_owned(),
            },
            ProposedAction {
                title: "Turn Off Ghost".to_owned(),
                service: "light.turn_off".to_owned(),
                entity_id: "light.does_not_exist".to_owned(),
            },
            ProposedAction {
                title: "Turn Off Garage Light Very Long Title".to_owned(),
                service: "light.turn_off".to_owned(),
                entity_id: "light.garage".to_owned(),
            },
        ],
    );
    let valid: HashSet<String> = ["cover.garage_door", "lock.front_door", "light.garage"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert!(mgr.dispatch(&verdict, 1000.0, Some(&valid)).await.unwrap());
    let sent_guard = sent.lock().unwrap();
    let actions = sent_guard[0]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 3);
    assert_eq!(
        actions[0],
        json!({
            "action": "HAMON|cover.close_cover|cover.garage_door|2800",
            "title": "Close Garage Door",
        })
    );
    assert_eq!(
        actions[1]["action"],
        json!("HAMON|light.turn_off|light.garage|2800")
    );
    assert!(actions[1]["title"].as_str().unwrap().chars().count() <= 24);
    assert_eq!(
        actions[2],
        json!({
            "action": "HAMON_LEARN|garage_left_open",
            "title": "Normal (Learn)",
        })
    );
    drop(sent_guard);

    let learned = mgr.apply_learned_baseline("garage_left_open");
    assert_eq!(
        learned.as_deref(),
        Some("Garage door open briefly around 22:00 is normal.")
    );
    let content = fs::read_to_string(&baseline).unwrap();
    assert!(content.contains("## Learned Patterns"));
    assert!(
        content.contains("- `garage_left_open`: Garage door open briefly around 22:00 is normal.")
    );
    assert!(mgr.apply_learned_baseline("garage_left_open").is_none());
}

#[test]
fn build_notification_actions_caps_at_two_proposed() {
    let verdict = make_verdict(
        true,
        "warning",
        "many_lights",
        "Lights left on",
        "Several lights on.",
        vec![],
        "",
        vec![
            ProposedAction {
                title: "Light 1".to_owned(),
                service: "light.turn_off".to_owned(),
                entity_id: "light.one".to_owned(),
            },
            ProposedAction {
                title: "Light 2".to_owned(),
                service: "light.turn_off".to_owned(),
                entity_id: "light.two".to_owned(),
            },
            ProposedAction {
                title: "Light 3".to_owned(),
                service: "light.turn_off".to_owned(),
                entity_id: "light.three".to_owned(),
            },
        ],
    );
    let actions = build_notification_actions(&verdict, None, 500.0, 600.0);
    assert_eq!(actions.len(), 3);
    assert!(actions[0]["action"].as_str().unwrap().ends_with("|1100"));
    assert_eq!(actions[2]["action"], json!("HAMON_LEARN|many_lights"));
}

#[tokio::test]
async fn suggested_notes_reading_hash_and_info_nudge() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let webhook = root.join("notify-webhook-url");
    fs::write(&webhook, "https://ha.invalid/api/webhook/test\n").unwrap();
    let sent: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_clone = Arc::clone(&sent);

    let mgr = AlertManager::new(
        root.join("state.json"),
        root.join("journal.jsonl"),
        root.join("notes.md"),
        &webhook,
        None,
        21_600.0,
        5 * 1024 * 1024,
    )
    .with_post_fn(Arc::new(move |_url, payload, _timeout| {
        sent_clone.lock().unwrap().push(payload.clone());
        Ok(200)
    }));

    assert_eq!(mgr.read_suggested_notes(), [] as [String; 0]);
    assert!(mgr.record_baseline_note("CT 13 is HVAC blower", "ct13_hvac"));
    assert_eq!(
        mgr.read_suggested_notes(),
        vec!["- `ct13_hvac`: CT 13 is HVAC blower".to_owned()]
    );
    mgr.record_reviewed_notes_hash("abc123");
    assert_eq!(mgr.last_reviewed_notes_hash(), "abc123");
    assert!(
        mgr.send_info_nudge("baseline_review", "Baseline Review Ready", "1 note waiting")
            .await
            .unwrap()
    );
    let sent_guard = sent.lock().unwrap();
    assert_eq!(sent_guard[0]["severity"], json!("info"));
    assert_eq!(sent_guard[0]["notify_info"], json!(true));
}

#[test]
fn benign_clearance_tracker_suppresses_non_urgent_repeat_escalations() {
    let mut tracker = BenignClearanceTracker::new(1800.0, 7200.0, 6);
    tracker.record(
        ["sensor.ct_clamp_4", "sensor.ct_clamp_a", "lock.front_door"],
        "CT Clamp 4 is a normal kitchen cooking appliance.",
        1000.0,
    );
    assert_eq!(
        tracker.active_notes(1500.0),
        vec!["CT Clamp 4 is a normal kitchen cooking appliance.".to_owned()]
    );

    let ct4_ev = SemanticEvent {
        timestamp: 1200.0,
        entity_id: "sensor.ct_clamp_4".to_owned(),
        friendly_name: "CT Clamp 4".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("1800".to_owned()),
        new_state: "10".to_owned(),
        detail: "1800W -> 10W".to_owned(),
        urgent: false,
        aliases: vec![],
    };
    assert!(tracker.is_suppressed(
        std::slice::from_ref(&ct4_ev),
        &["sensor.ct_clamp_4".to_owned()],
        1200.0
    ));

    let urgent_ev = SemanticEvent {
        new_state: "unavailable".to_owned(),
        detail: "1800W -> unavailable".to_owned(),
        urgent: true,
        ..ct4_ev.clone()
    };
    assert!(!tracker.is_suppressed(&[urgent_ev], &["sensor.ct_clamp_4".to_owned()], 1200.0));

    let lock_ev = SemanticEvent {
        timestamp: 1200.0,
        entity_id: "lock.front_door".to_owned(),
        friendly_name: "Front Door".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("locked".to_owned()),
        new_state: "unlocked".to_owned(),
        detail: "locked -> unlocked".to_owned(),
        urgent: false,
        aliases: vec![],
    };
    assert!(!tracker.is_suppressed(&[lock_ev], &["lock.front_door".to_owned()], 1200.0));

    let other_ev = SemanticEvent {
        timestamp: 1200.0,
        entity_id: "sensor.ct_clamp_7".to_owned(),
        friendly_name: "CT Clamp 7".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("0".to_owned()),
        new_state: "1500".to_owned(),
        detail: "0W -> 1500W".to_owned(),
        urgent: false,
        aliases: vec![],
    };
    assert!(!tracker.is_suppressed(
        &[ct4_ev.clone(), other_ev],
        &[
            "sensor.ct_clamp_4".to_owned(),
            "sensor.ct_clamp_7".to_owned()
        ],
        1200.0
    ));

    assert!(!tracker.is_suppressed(&[ct4_ev], &["sensor.ct_clamp_4".to_owned()], 3000.0));
    assert_eq!(tracker.active_notes(3000.0).len(), 1);
    assert_eq!(tracker.active_notes(9000.0), [] as [String; 0]);
}

#[test]
fn benign_clearance_ignores_hallucinated_eoi_and_dedups_by_entity_set() {
    let mut tracker = BenignClearanceTracker::new(7200.0, 21_600.0, 6);
    tracker.record(["sensor.ct_clamp_11"], "First CT11 note", 100.0);
    tracker.record(["sensor.ct_clamp_11"], "Updated CT11 note", 200.0);
    assert_eq!(
        tracker.active_notes(250.0),
        vec!["Updated CT11 note".to_owned()]
    );

    let ct11_ev = SemanticEvent {
        timestamp: 300.0,
        entity_id: "sensor.ct_clamp_11".to_owned(),
        friendly_name: "CT Clamp 11".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("61".to_owned()),
        new_state: "7.9".to_owned(),
        detail: "61W -> 7.9W".to_owned(),
        urgent: false,
        aliases: vec![],
    };
    assert!(tracker.is_suppressed(
        &[ct11_ev],
        &[
            "sensor.ct_clamp_11".to_owned(),
            "sensor.hallucinated_truncated_id".to_owned()
        ],
        300.0
    ));

    for idx in 0..6 {
        tracker.record(
            [format!("sensor.extra_{idx}")],
            &format!("Note {idx}"),
            400.0 + f64::from(idx),
        );
    }
    let notes = tracker.active_notes(500.0);
    assert_eq!(notes.len(), 6);
    assert!(!notes.iter().any(|n| n == "Updated CT11 note"));
    assert!(notes.iter().any(|n| n == "Note 5"));
}

#[test]
fn read_audit_journal_summary_compacts_and_caps_bytes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let journal = root.join("journal.jsonl");
    let mgr = AlertManager::new(
        root.join("state.json"),
        &journal,
        root.join("notes.md"),
        root.join("missing"),
        None,
        21_600.0,
        5 * 1024 * 1024,
    );

    let big_events: Vec<Value> = (0..200)
        .map(|i| {
            json!({
                "entity_id": format!("sensor.bulk_{i}"),
                "kind": "state_change",
                "detail": format!("10.0W -> 20.0W {}", "x".repeat(60)),
            })
        })
        .collect();
    mgr.append_journal(&json!({
        "ts": 1_798_380_000.0,
        "source": "tier1_watch",
        "entities": [],
        "events": big_events,
        "reason": "Bulk power fluctuation",
        "note": "Check breaker load",
    }));
    mgr.append_journal(&json!({
        "ts": 1_798_380_060.0,
        "source": "tier2_escalation",
        "alert": false,
        "severity": "none",
        "notified": false,
        "fingerprint": "fridge_cycle",
        "title": "Normal fridge cycle",
        "message": "Matches compressor baseline.",
        "evidence": ["e".repeat(500)],
        "saved_transcript": "/tmp/long/path/transcript.jsonl",
    }));
    mgr.append_journal(&json!({
        "ts": 1_798_380_120.0,
        "source": "tier1_suppressed",
        "in_flight": true,
        "entities": ["sensor.ct_clamp_4"],
        "reason": "Duplicate while running",
    }));
    mgr.append_journal(&json!({
        "ts": 1_798_380_180.0,
        "source": "tier1_error",
        "event_count": 3,
        "error": "HTTP 503",
    }));
    mgr.append_journal(&json!({
        "ts": 1_798_380_240.0,
        "source": "tier2_error",
        "error": "bad json",
        "tier1_reason": "Door sensor blip",
    }));
    mgr.append_journal(&json!({
        "ts": 1_798_380_300.0,
        "source": "baseline_learned",
        "fingerprint": "ct11_normal",
        "note": "CT 11 cycles normally",
    }));
    mgr.append_journal(&json!({
        "ts": 1_798_380_360.0,
        "source": "baseline_review",
        "note_count": 2,
        "notified": true,
    }));
    let mut file = fs::OpenOptions::new().append(true).open(&journal).unwrap();
    writeln!(file, "not valid json line").unwrap();

    let raw_bytes = mgr.read_recent_journal(100).len();
    let summary = mgr.read_audit_journal_summary(100, DEFAULT_AUDIT_JOURNAL_MAX_BYTES);
    assert!(raw_bytes > 20_000);
    assert!(summary.len() < 2_000);
    assert!(summary.contains("events=200"));
    assert!(summary.contains("sensor.bulk_0"));
    assert!(!summary.contains(&"x".repeat(20)));
    assert!(!summary.contains(&"e".repeat(50)));
    assert!(!summary.contains("transcript.jsonl"));
    let re = Regex::new(r"\[\d{4}-\d{2}-\d{2} \d{2}:\d{2}\] tier1_watch").unwrap();
    assert!(re.is_match(&summary));
    assert!(summary.contains("tier2_escalation alert=False severity=none notified=False"));
    assert!(summary.contains("tier1_suppressed (in_flight)"));
    assert!(summary.contains("tier1_error events=3 error=HTTP 503"));
    assert!(summary.contains("tier2_error error=bad json"));
    assert!(summary.contains("baseline_learned fp=ct11_normal"));
    assert!(summary.contains("baseline_review notes=2 notified=True"));
    assert!(summary.contains("- [raw] not valid json line"));

    let capped = mgr.read_audit_journal_summary(100, 500);
    assert!(capped.len() <= 500);
    assert!(capped.contains("older journal entries omitted to fit budget"));
    assert!(capped.contains("not valid json line"));
    assert!(!capped.contains("Bulk power fluctuation"));
}
