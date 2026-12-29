//! Integration tests for `AlertManager`, `BenignClearanceTracker`, and notification actions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::alerts::{
    AlertManager, AlertOptions, AlertPaths, LearnButton, build_notification_actions,
};
use ha_monitor::clearance::BenignClearanceTracker;
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::journal::{
    DEFAULT_AUDIT_JOURNAL_MAX_BYTES, JournalEntry, JournalEventRef, VerdictJournal,
};
use ha_monitor::storage::MonitorStore;
use ha_monitor::tier2::{ProposedAction, Tier2Verdict};
use ha_monitor::{Severity, build_http_client};
use regex::Regex;
use serde_json::{Value, json};
use tempfile::tempdir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn make_verdict(
    severity: Severity,
    fingerprint: &str,
    title: &str,
    message: &str,
    evidence: Vec<&str>,
    suggested_baseline_note: &str,
    proposed_actions: Vec<ProposedAction>,
) -> Tier2Verdict {
    Tier2Verdict {
        alert: severity.is_alertable(),
        severity,
        fingerprint: fingerprint.to_owned(),
        title: title.to_owned(),
        summary: String::new(),
        message: message.to_owned(),
        evidence: evidence.into_iter().map(str::to_owned).collect(),
        suggested_baseline_note: suggested_baseline_note.to_owned(),
        proposed_actions,
        raw_status: "SUCCESS".to_owned(),
        conversation_id: String::new(),
    }
}

fn action(title: &str, service: &str, entity_id: &str) -> ProposedAction {
    ProposedAction {
        title: title.to_owned(),
        service: service.to_owned(),
        entity_id: entity_id.to_owned(),
    }
}

fn sem_event(
    secs: i64,
    entity_id: &str,
    new_state: &str,
    detail: &str,
    urgent: bool,
) -> SemanticEvent {
    SemanticEvent {
        timestamp: ts(secs),
        entity_id: entity_id.to_owned(),
        friendly_name: entity_id.to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("0".to_owned()),
        new_state: new_state.to_owned(),
        detail: detail.to_owned(),
        urgent,
        aliases: vec![],
    }
}

async fn mock_webhook(root: &Path) -> (MockServer, PathBuf) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhook/test"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let webhook = root.join("notify-webhook-url");
    fs::write(&webhook, format!("{}/api/webhook/test\n", server.uri())).unwrap();
    (server, webhook)
}

fn make_mgr(
    store: MonitorStore,
    root: &Path,
    webhook: PathBuf,
    baseline: Option<PathBuf>,
    options: AlertOptions,
) -> AlertManager {
    AlertManager::new(
        store,
        AlertPaths {
            suggested_notes_file: root.join("notes.md"),
            webhook_url_file: webhook,
            baseline_file: baseline,
        },
        build_http_client().unwrap(),
        options,
    )
}

#[tokio::test]
async fn cooldown_escalation_and_baseline_note_dedup() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (server, webhook) = mock_webhook(root).await;
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        webhook,
        None,
        AlertOptions {
            cooldown: Duration::from_hours(1),
            ..AlertOptions::default()
        },
    );

    let warn = make_verdict(
        Severity::Warning,
        "rack_warm",
        "Rack warm",
        "Closet 1 elevated",
        vec!["temp=88F"],
        "Closet 1 hits 88F during backups",
        vec![],
    );
    assert!(
        mgr.dispatch(&warn, ts(1000), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(
        !mgr.dispatch(&warn, ts(1500), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    let crit = make_verdict(
        Severity::Critical,
        "rack_warm",
        "Rack overheating",
        "Closet 1 at 96F",
        vec!["temp=96F"],
        "Closet 1 hits 88F during backups",
        vec![],
    );
    assert!(
        mgr.dispatch(&crit, ts(1600), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert!(
        mgr.dispatch(&crit, ts(6000), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 3);

    let notes = fs::read_to_string(root.join("notes.md")).unwrap();
    assert_eq!(notes.matches("Closet 1 hits 88F during backups").count(), 1);
}

#[test]
fn journal_retention_prunes_oldest_rows() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        root.join("missing"),
        None,
        AlertOptions {
            max_journal_rows: 2,
            ..AlertOptions::default()
        },
    );
    for (secs, note) in [(1, "first"), (2, "second"), (3, "third")] {
        mgr.append_journal_entry(
            ts(secs),
            &JournalEntry::Tier1Watch {
                reason: note,
                note,
                entities: &[],
                events: vec![],
            },
        );
    }
    let recent = mgr.read_recent_journal(10);
    assert!(!recent.contains("\"first\""));
    assert!(recent.contains("\"second\""));
    assert!(recent.contains("\"third\""));
}

#[tokio::test]
async fn dynamic_actions_validation_and_learn_baseline() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (server, webhook) = mock_webhook(root).await;
    let baseline = root.join("home-baseline.md");
    fs::write(&baseline, "# Home Baseline\n\n- Initial rule\n").unwrap();
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        webhook,
        Some(baseline.clone()),
        AlertOptions::default(),
    );

    let verdict = make_verdict(
        Severity::Warning,
        "garage_left_open",
        "Garage left open",
        "Garage door open for 25 minutes while asleep.",
        vec!["cover.garage_door=open"],
        "Garage door open briefly around 22:00 is normal.",
        vec![
            action(
                "Close Garage Door",
                "cover.close_cover",
                "cover.garage_door",
            ),
            action("Unlock Front Door", "lock.unlock", "lock.front_door"),
            action("Wrong Domain", "cover.close_cover", "light.garage"),
            action("Turn Off Ghost", "light.turn_off", "light.does_not_exist"),
            action(
                "Turn Off Garage Light Very Long Title",
                "light.turn_off",
                "light.garage",
            ),
        ],
    );
    let valid: BTreeSet<String> = ["cover.garage_door", "lock.front_door", "light.garage"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert!(
        mgr.dispatch(&verdict, ts(1000), Some(&valid), LearnButton::Include)
            .await
            .unwrap()
    );
    let reqs = server.received_requests().await.unwrap();
    let payload: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let actions = payload["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 3);
    assert_eq!(
        actions[0],
        json!({"action": "HAMON|cover.close_cover|cover.garage_door|2800", "title": "Close Garage Door"})
    );
    assert_eq!(
        actions[1]["action"],
        json!("HAMON|light.turn_off|light.garage|2800")
    );
    assert!(actions[1]["title"].as_str().unwrap().chars().count() <= 24);
    assert_eq!(
        actions[2],
        json!({"action": "HAMON_LEARN|garage_left_open", "title": "Normal (Learn)"})
    );

    assert_eq!(
        mgr.apply_learned_baseline("garage_left_open").as_deref(),
        Some("Garage door open briefly around 22:00 is normal.")
    );
    let content = fs::read_to_string(&baseline).unwrap();
    assert!(content.contains("## Learned Patterns"));
    assert!(
        content.contains("- `garage_left_open`: Garage door open briefly around 22:00 is normal.")
    );
    assert!(mgr.apply_learned_baseline("garage_left_open").is_none());
}

#[tokio::test]
async fn apply_learned_baseline_preserves_pending_note_on_write_failure() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (_server, webhook) = mock_webhook(root).await;
    let bad_baseline = root.join("baseline-is-a-dir");
    fs::create_dir_all(&bad_baseline).unwrap();
    let store = MonitorStore::open(root.join("ha-monitor.db")).unwrap();
    let mgr = make_mgr(
        store.clone(),
        root,
        webhook,
        Some(bad_baseline),
        AlertOptions::default(),
    );

    let verdict = make_verdict(
        Severity::Warning,
        "unwritable_fp",
        "Unwritable test",
        "Check baseline preservation.",
        vec![],
        "Preserve me if baseline write fails.",
        vec![],
    );
    assert!(
        mgr.dispatch(&verdict, ts(1000), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert!(mgr.apply_learned_baseline("unwritable_fp").is_none());
    assert_eq!(
        store
            .peek_learned_baseline_note("unwritable_fp", "unwritable_fp")
            .unwrap()
            .as_deref(),
        Some("Preserve me if baseline write fails.")
    );
}

#[test]
fn build_notification_actions_caps_at_two_proposed() {
    let verdict = make_verdict(
        Severity::Warning,
        "many_lights",
        "Lights left on",
        "Several lights on.",
        vec![],
        "",
        vec![
            action("Light 1", "light.turn_off", "light.one"),
            action("Light 2", "light.turn_off", "light.two"),
            action("Light 3", "light.turn_off", "light.three"),
        ],
    );
    let actions = build_notification_actions(
        &verdict,
        None,
        ts(500),
        Duration::from_mins(10),
        LearnButton::Include,
    );
    assert_eq!(actions.len(), 3);
    assert!(actions[0].action.ends_with("|1100"));
    assert_eq!(actions[2].action, "HAMON_LEARN|many_lights");
}

#[test]
fn build_notification_actions_omits_learn_button_when_requested() {
    let verdict = make_verdict(
        Severity::Warning,
        "audit_findings",
        "Deep Audit",
        "Multiple findings.",
        vec![],
        "",
        vec![
            action("Light 1", "light.turn_off", "light.one"),
            action("Light 2", "light.turn_off", "light.two"),
            action("Light 3", "light.turn_off", "light.three"),
        ],
    );
    let actions = build_notification_actions(
        &verdict,
        None,
        ts(500),
        Duration::from_mins(10),
        LearnButton::Omit,
    );
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].action, "HAMON|light.turn_off|light.one|1100");
    assert_eq!(actions[1].action, "HAMON|light.turn_off|light.two|1100");

    let no_actions = make_verdict(
        Severity::Info,
        "audit_digest",
        "Deep Audit",
        "Multiple recommendations.",
        vec![],
        "",
        vec![],
    );
    assert_eq!(
        build_notification_actions(
            &no_actions,
            None,
            ts(500),
            Duration::from_mins(10),
            LearnButton::Omit,
        ),
        [] as [ha_monitor::alerts::NotificationAction; 0]
    );
}

#[tokio::test]
async fn dispatch_omit_learn_button_omits_action_and_keeps_cooldown() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (server, webhook) = mock_webhook(root).await;
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        webhook,
        None,
        AlertOptions {
            cooldown: Duration::from_hours(1),
            ..AlertOptions::default()
        },
    );
    let verdict = make_verdict(
        Severity::Warning,
        "audit_multi",
        "Deep Audit",
        "1. Finding one.\n2. Finding two.",
        vec![],
        "Should still record suggested note for review.",
        vec![action(
            "Close Garage",
            "cover.close_cover",
            "cover.garage_door",
        )],
    );
    assert!(
        mgr.dispatch(&verdict, ts(1000), None, LearnButton::Omit)
            .await
            .unwrap()
    );
    let reqs = server.received_requests().await.unwrap();
    let payload: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let actions = payload["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(
        actions[0]["action"],
        json!("HAMON|cover.close_cover|cover.garage_door|2800")
    );
    assert_eq!(mgr.active_fingerprints(ts(1100)), vec!["audit_multi"]);
    assert!(
        !mgr.dispatch(&verdict, ts(1200), None, LearnButton::Omit)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn suggested_notes_reading_hash_and_info_nudge() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (server, webhook) = mock_webhook(root).await;
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        webhook,
        None,
        AlertOptions::default(),
    );

    assert_eq!(mgr.read_suggested_notes(), [] as [String; 0]);
    assert!(mgr.record_baseline_note("CT 13 is HVAC blower", "ct13_hvac"));
    assert_eq!(
        mgr.read_suggested_notes(),
        vec!["- `ct13_hvac`: CT 13 is HVAC blower"]
    );
    mgr.record_reviewed_notes_hash("abc123");
    assert_eq!(mgr.last_reviewed_notes_hash(), "abc123");
    assert!(
        mgr.send_info_nudge("baseline_review", "Baseline Review Ready", "1 note waiting")
            .await
            .unwrap()
    );
    let reqs = server.received_requests().await.unwrap();
    let payload: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(payload["severity"], json!("info"));
    assert_eq!(payload["notify_info"], json!(true));
    assert_eq!(payload["summary"], json!("1 note waiting"));
    assert_eq!(payload["message"], json!("1 note waiting"));
}

#[tokio::test]
async fn dispatch_sends_plain_text_push_summary_and_full_markdown_message() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (server, webhook) = mock_webhook(root).await;
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        webhook,
        None,
        AlertOptions::default(),
    );

    let full_markdown = format!(
        "1. **Mini Fridge** at `0.0W` for 18.6h.\n2. **Vacuum** stalled. {}",
        "detail ".repeat(80)
    );
    let mut explicit = make_verdict(
        Severity::Warning,
        "audit_explicit",
        "Deep Audit",
        &full_markdown,
        vec!["ev1"],
        "",
        vec![],
    );
    explicit.summary =
        "  - **Mini fridge** `0W` (18.6h)\n\n  - Vacuum stalled in resumable/pause  ".to_owned();
    assert!(
        mgr.dispatch(&explicit, ts(1000), None, LearnButton::Include)
            .await
            .unwrap()
    );

    let fallback = make_verdict(
        Severity::Warning,
        "audit_fallback",
        "Deep Audit Fallback",
        &full_markdown,
        vec![],
        "",
        vec![],
    );
    assert!(
        mgr.dispatch(&fallback, ts(1010), None, LearnButton::Include)
            .await
            .unwrap()
    );

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);

    let p1: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(
        p1["summary"],
        json!("- Mini fridge 0W (18.6h)\n- Vacuum stalled in resumable/pause")
    );
    assert_eq!(p1["message"], json!(full_markdown));

    let p2: Value = serde_json::from_slice(&reqs[1].body).unwrap();
    let fallback_summary = p2["summary"].as_str().unwrap();
    assert!(fallback_summary.chars().count() <= ha_monitor::alerts::MAX_PUSH_SUMMARY_CHARS);
    assert!(fallback_summary.ends_with("..."));
    assert!(!fallback_summary.contains("**"));
    assert!(!fallback_summary.contains('`'));
    assert!(fallback_summary.starts_with("1. Mini Fridge at 0.0W for 18.6h."));
    assert_eq!(p2["message"], json!(full_markdown));
}

#[test]
fn benign_clearance_tracker_suppresses_non_urgent_repeat_escalations() {
    let mut tracker =
        BenignClearanceTracker::new(Duration::from_mins(30), Duration::from_hours(2), 6);
    tracker.record(
        ["sensor.ct_clamp_4", "sensor.ct_clamp_a", "lock.front_door"],
        "CT Clamp 4 is a normal kitchen cooking appliance.",
        ts(1000),
    );
    assert_eq!(
        tracker.active_notes(ts(1500)),
        vec!["CT Clamp 4 is a normal kitchen cooking appliance."]
    );

    let ct4 = sem_event(1200, "sensor.ct_clamp_4", "10", "1800W -> 10W", false);
    assert!(tracker.is_suppressed(std::slice::from_ref(&ct4), ts(1200)));
    let urgent = sem_event(
        1200,
        "sensor.ct_clamp_4",
        "unavailable",
        "1800W -> unavailable",
        true,
    );
    assert!(!tracker.is_suppressed(&[urgent], ts(1200)));
    let lock = sem_event(
        1200,
        "lock.front_door",
        "unlocked",
        "locked -> unlocked",
        false,
    );
    assert!(!tracker.is_suppressed(&[lock], ts(1200)));
    let other = sem_event(1200, "sensor.ct_clamp_7", "1500", "0W -> 1500W", false);
    assert!(!tracker.is_suppressed(&[ct4.clone(), other], ts(1200)));
    assert!(!tracker.is_suppressed(&[ct4], ts(3000)));
    assert_eq!(tracker.active_notes(ts(3000)).len(), 1);
    assert_eq!(tracker.active_notes(ts(9000)), [] as [String; 0]);
}

#[test]
fn benign_clearance_dedups_by_entity_set_and_evicts_oldest() {
    let mut tracker =
        BenignClearanceTracker::new(Duration::from_hours(2), Duration::from_hours(6), 6);
    tracker.record(["sensor.ct_clamp_11"], "First CT11 note", ts(100));
    tracker.record(["sensor.ct_clamp_11"], "Updated CT11 note", ts(200));
    assert_eq!(tracker.active_notes(ts(250)), vec!["Updated CT11 note"]);
    assert!(tracker.is_suppressed(
        &[sem_event(
            300,
            "sensor.ct_clamp_11",
            "7.9",
            "61W -> 7.9W",
            false
        )],
        ts(300)
    ));
    for idx in 0..6 {
        tracker.record(
            [format!("sensor.extra_{idx}")],
            &format!("Note {idx}"),
            ts(400 + i64::from(idx)),
        );
    }
    let notes = tracker.active_notes(ts(500));
    assert_eq!(notes.len(), 6);
    assert!(!notes.iter().any(|n| n == "Updated CT11 note"));
    assert!(notes.iter().any(|n| n == "Note 5"));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies compaction and byte-capping across every journal entry variant"
)]
fn read_audit_journal_summary_compacts_and_caps_bytes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let store = MonitorStore::open(root.join("ha-monitor.db")).unwrap();
    let mgr = make_mgr(
        store.clone(),
        root,
        root.join("missing"),
        None,
        AlertOptions::default(),
    );

    let bulk_ids: Vec<String> = (0..200).map(|i| format!("sensor.bulk_{i}")).collect();
    let bulk_detail = format!("10.0W -> 20.0W {}", "x".repeat(60));
    let events = bulk_ids
        .iter()
        .map(|eid| JournalEventRef {
            entity_id: eid,
            kind: "state_change",
            detail: &bulk_detail,
        })
        .collect();
    let fridge_verdict = make_verdict(
        Severity::None,
        "fridge_cycle",
        "Normal fridge cycle",
        "Matches compressor baseline.",
        vec![],
        "",
        vec![],
    );
    let fridge_verdict = Tier2Verdict {
        evidence: vec!["e".repeat(500)],
        ..fridge_verdict
    };
    let ct4 = vec!["sensor.ct_clamp_4".to_owned()];

    mgr.append_journal_entry(
        ts(1_798_380_000),
        &JournalEntry::Tier1Watch {
            reason: "Bulk power fluctuation",
            note: "Check breaker load",
            entities: &[],
            events,
        },
    );
    mgr.append_journal_entry(
        ts(1_798_380_060),
        &JournalEntry::Tier2Escalation {
            tier1_reason: "Fridge cycle",
            proposed_actions: &[],
            verdict: VerdictJournal::from_verdict(
                &fridge_verdict,
                Some("/tmp/long/path/transcript.jsonl"),
                false,
            ),
        },
    );
    mgr.append_journal_entry(
        ts(1_798_380_120),
        &JournalEntry::Tier1Suppressed {
            reason: "Duplicate while running",
            entities: &ct4,
            in_flight: true,
        },
    );
    mgr.append_journal_entry(
        ts(1_798_380_180),
        &JournalEntry::Tier1Error {
            event_count: 3,
            error: "HTTP 503",
        },
    );
    mgr.append_journal_entry(
        ts(1_798_380_240),
        &JournalEntry::Tier2Error {
            tier1_reason: "Door sensor blip",
            error: "bad json",
        },
    );
    mgr.append_journal_entry(
        ts(1_798_380_300),
        &JournalEntry::BaselineLearned {
            fingerprint: "ct11_normal",
            note: "CT 11 cycles normally",
        },
    );
    mgr.append_journal_entry(
        ts(1_798_380_360),
        &JournalEntry::BaselineReview {
            note_count: 2,
            conversation_id: "curator-1",
            notified: true,
        },
    );
    store
        .append_journal(ts(1_798_380_400), "raw", "not valid json line", 10_000)
        .unwrap();

    let raw_bytes = mgr.read_recent_journal(100).len();
    let summary = mgr.read_audit_journal_summary(100, DEFAULT_AUDIT_JOURNAL_MAX_BYTES);
    assert!(raw_bytes > 20_000);
    assert!(summary.len() < 2_000);
    assert!(summary.contains("events=200"));
    assert!(summary.contains("sensor.bulk_0"));
    assert!(!summary.contains(&"x".repeat(20)));
    assert!(!summary.contains(&"e".repeat(50)));
    assert!(!summary.contains("transcript.jsonl"));
    assert!(
        Regex::new(r"\[\d{4}-\d{2}-\d{2} \d{2}:\d{2}\] tier1_watch")
            .unwrap()
            .is_match(&summary)
    );
    assert!(summary.contains("tier2_escalation alert=false severity=none notified=false"));
    assert!(summary.contains("tier1_suppressed (in_flight)"));
    assert!(summary.contains("tier1_error events=3 error=HTTP 503"));
    assert!(summary.contains("tier2_error error=bad json"));
    assert!(summary.contains("baseline_learned fp=ct11_normal"));
    assert!(summary.contains("baseline_review notes=2 notified=true"));
    assert!(summary.contains("- [raw] not valid json line"));

    let capped = mgr.read_audit_journal_summary(100, 500);
    assert!(capped.len() <= 500);
    assert!(capped.contains("older journal entries omitted to fit budget"));
    assert!(capped.contains("not valid json line"));
    assert!(!capped.contains("Bulk power fluctuation"));
}

#[tokio::test]
async fn cross_process_wal_store_shares_state_without_clobbering() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let db_path = root.join("ha-monitor.db");
    let (_server, webhook) = mock_webhook(root).await;
    let opts = AlertOptions {
        cooldown: Duration::from_hours(1),
        ..AlertOptions::default()
    };

    let daemon_mgr = make_mgr(
        MonitorStore::open(&db_path).unwrap(),
        root,
        webhook.clone(),
        None,
        opts,
    );
    let audit_mgr = make_mgr(
        MonitorStore::open(&db_path).unwrap(),
        root,
        webhook,
        None,
        opts,
    );

    let audit_verdict = make_verdict(
        Severity::Warning,
        "stale_hold",
        "Stale hold",
        "Bypass active for 4h",
        vec![],
        "",
        vec![],
    );
    assert!(
        audit_mgr
            .dispatch(&audit_verdict, ts(1000), None, LearnButton::Omit)
            .await
            .unwrap()
    );
    audit_mgr.record_reviewed_notes_hash("hash-from-review-process");

    assert_eq!(daemon_mgr.active_fingerprints(ts(1100)), vec!["stale_hold"]);
    assert!(!daemon_mgr.should_notify(&audit_verdict, ts(1100)));
    assert_eq!(
        daemon_mgr.last_reviewed_notes_hash(),
        "hash-from-review-process"
    );

    let other_verdict = make_verdict(
        Severity::Warning,
        "garage_open",
        "Garage open",
        "Open 15m",
        vec![],
        "",
        vec![],
    );
    assert!(
        daemon_mgr
            .dispatch(&other_verdict, ts(1200), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert_eq!(
        audit_mgr.active_fingerprints(ts(1300)),
        vec!["garage_open", "stale_hold"]
    );
    assert_eq!(
        audit_mgr.last_reviewed_notes_hash(),
        "hash-from-review-process"
    );
}

#[test]
fn legacy_state_and_journal_migrate_once_into_sqlite() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let legacy_state = root.join("state.json");
    let legacy_journal = root.join("journal.jsonl");
    let db_path = root.join("ha-monitor.db");

    fs::write(
        &legacy_state,
        json!({
            "active_alerts": {
                "legacy_fp": {
                    "last_sent_ts": 5000.0,
                    "severity": "warning",
                    "suggested_baseline_note": "Legacy note",
                    "summary": "Legacy summary",
                    "title": "Legacy title",
                }
            },
            "last_reviewed_notes_hash": "legacy-hash",
            "pending_baseline_notes": {"legacy_fp": "Legacy pending note"},
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &legacy_journal,
        format!(
            "{}\nraw corrupted line\n",
            json!({"ts": 5000.0, "source": "tier1_watch", "reason": "Legacy watch"})
        ),
    )
    .unwrap();

    let store = MonitorStore::open_with_legacy_migration(
        &db_path,
        Some(&legacy_state),
        Some(&legacy_journal),
    )
    .unwrap();
    let mgr = make_mgr(
        store,
        root,
        root.join("missing"),
        Some(root.join("home-baseline.md")),
        AlertOptions::default(),
    );
    assert_eq!(mgr.active_fingerprints(ts(5100)), vec!["legacy_fp"]);
    assert_eq!(mgr.last_reviewed_notes_hash(), "legacy-hash");
    let journal = mgr.read_recent_journal(10);
    assert!(journal.contains("Legacy watch"));
    assert!(journal.contains("raw corrupted line"));

    let store2 = MonitorStore::open_with_legacy_migration(
        &db_path,
        Some(&legacy_state),
        Some(&legacy_journal),
    )
    .unwrap();
    assert_eq!(store2.read_recent_journal(10).unwrap().len(), 2);
}

#[test]
fn benign_clearance_tracker_persists_across_restarts() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("ha-monitor.db");
    let mut tracker1 =
        BenignClearanceTracker::new(Duration::from_hours(2), Duration::from_hours(6), 6)
            .with_store(MonitorStore::open(&db_path).unwrap(), ts(1000));
    tracker1.record(
        ["sensor.ct_clamp_4"],
        "CT 4 fridge compressor cycle is normal.",
        ts(1000),
    );

    let mut tracker2 =
        BenignClearanceTracker::new(Duration::from_hours(2), Duration::from_hours(6), 6)
            .with_store(MonitorStore::open(&db_path).unwrap(), ts(2000));
    assert_eq!(
        tracker2.active_notes(ts(2000)),
        vec!["CT 4 fridge compressor cycle is normal."]
    );
    assert!(tracker2.is_suppressed(
        &[sem_event(
            2000,
            "sensor.ct_clamp_4",
            "180",
            "10W -> 180W",
            false
        )],
        ts(2000)
    ));
}

#[tokio::test]
async fn webhook_error_redacts_secret_url_and_non_2xx_returns_false() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let secret = "SUPER_SECRET_WEBHOOK_TOKEN_987654";

    // Bind and immediately drop a TCP listener to obtain a closed local port deterministically.
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let bad_webhook = root.join("bad-webhook");
    fs::write(
        &bad_webhook,
        format!("http://127.0.0.1:{closed_port}/api/webhook/{secret}\n"),
    )
    .unwrap();
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        bad_webhook,
        None,
        AlertOptions::default(),
    );
    let verdict = make_verdict(Severity::Warning, "fp_secret", "T", "M", vec![], "", vec![]);
    let err = mgr
        .dispatch(&verdict, ts(1000), None, LearnButton::Include)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains(secret));
    assert!(!format!("{err:?}").contains(secret));

    // Non-2xx returns Ok(false) and does not record active cooldown.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhook/fail"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    let fail_webhook = root.join("fail-webhook");
    fs::write(
        &fail_webhook,
        format!("{}/api/webhook/fail\n", server.uri()),
    )
    .unwrap();
    let fail_mgr = make_mgr(
        MonitorStore::open(root.join("fail.db")).unwrap(),
        root,
        fail_webhook,
        None,
        AlertOptions::default(),
    );
    assert!(
        !fail_mgr
            .dispatch(&verdict, ts(1000), None, LearnButton::Include)
            .await
            .unwrap()
    );
    assert_eq!(fail_mgr.active_fingerprints(ts(1000)), [] as [String; 0]);

    // Missing webhook URL file returns Ok(false).
    let missing_mgr = make_mgr(
        MonitorStore::open(root.join("missing.db")).unwrap(),
        root,
        root.join("does-not-exist"),
        None,
        AlertOptions::default(),
    );
    assert!(
        !missing_mgr
            .send_info_nudge("fp", "title", "msg")
            .await
            .unwrap()
    );
}

#[test]
fn baseline_notes_structured_dedup_sanitization_and_concurrency() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let notes_path = root.join("notes.md");
    fs::write(
        &notes_path,
        "# Suggested Baseline Notes\n\n- Do NOT ignore: garage door opens at 2am\n",
    )
    .unwrap();
    let mgr = make_mgr(
        MonitorStore::open(root.join("ha-monitor.db")).unwrap(),
        root,
        root.join("missing"),
        None,
        AlertOptions::default(),
    );

    // Substring of existing negated rule is NOT dropped.
    assert!(mgr.record_baseline_note("garage door opens", "door_fp"));
    // Exact duplicate IS dropped.
    assert!(!mgr.record_baseline_note("garage door opens", "door_fp_2"));
    // Backticks and newlines in fingerprint are sanitized into a single bullet line.
    assert!(mgr.record_baseline_note("benign rule", "bad`\n- injected: true\n`"));
    let lines = mgr.read_suggested_notes();
    assert_eq!(lines.len(), 3);
    assert!(lines[2].starts_with("- `bad__-_injected:_true__`: benign rule"));

    // Concurrent writers serialize cleanly without dropping or duplicating entries.
    let shared_root = root.join("concurrent");
    let shared_mgr = make_mgr(
        MonitorStore::open(shared_root.join("ha-monitor.db")).unwrap(),
        &shared_root,
        shared_root.join("missing"),
        None,
        AlertOptions::default(),
    );
    std::thread::scope(|s| {
        for _ in 0..8 {
            let m = shared_mgr.clone();
            s.spawn(move || {
                m.record_baseline_note("shared concurrent note", "conc_fp");
            });
        }
    });
    assert_eq!(shared_mgr.read_suggested_notes().len(), 1);
}

#[test]
fn legacy_migration_retries_after_corrupt_state_and_enforces_db_perms() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let db_path = data_dir.join("ha-monitor.db");
    let legacy_state = tmp.path().join("state.json");
    fs::write(&legacy_state, "{not valid json").unwrap();

    let store1 =
        MonitorStore::open_with_legacy_migration(&db_path, Some(&legacy_state), None).unwrap();
    assert_eq!(
        fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&db_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(store1.get_meta("legacy_migrated").unwrap(), None);
    drop(store1);

    // Fixing state.json allows migration to succeed on next open.
    fs::write(
        &legacy_state,
        json!({"last_reviewed_notes_hash": "recovered-hash"}).to_string(),
    )
    .unwrap();
    let store2 =
        MonitorStore::open_with_legacy_migration(&db_path, Some(&legacy_state), None).unwrap();
    assert_eq!(
        store2
            .get_meta("last_reviewed_notes_hash")
            .unwrap()
            .as_deref(),
        Some("recovered-hash")
    );
    assert_eq!(
        store2.get_meta("legacy_migrated").unwrap().as_deref(),
        Some("1")
    );

    // Future user_version is rejected.
    let future_db = tmp.path().join("future.db");
    let raw = rusqlite::Connection::open(&future_db).unwrap();
    raw.pragma_update(None, "user_version", 99i64).unwrap();
    drop(raw);
    assert!(matches!(
        MonitorStore::open(&future_db).unwrap_err(),
        ha_monitor::storage::StorageError::UnsupportedSchemaVersion(99)
    ));
}

#[test]
fn benign_clearance_omits_prompt_note_for_never_suppress_only_entities() {
    let mut tracker =
        BenignClearanceTracker::new(Duration::from_hours(2), Duration::from_hours(6), 6);
    tracker.record(
        ["lock.front_door", "cover.garage_door"],
        "Do not re-escalate front door unlock",
        ts(1000),
    );
    assert_eq!(tracker.active_notes(ts(1100)), [] as [String; 0]);
}
