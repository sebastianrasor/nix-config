//! Integration tests for daemon Tier-2 decoupling, flush-time snapshots, and in-flight dedup.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ha_monitor::alerts::{AlertManager, BenignClearanceTracker};
use ha_monitor::config::MonitorConfig;
use ha_monitor::daemon::{SharedEpisodeState, process_episode, run_audit_with};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::state::{EntityState, ShadowState};
use ha_monitor::storage::MonitorStore;
use ha_monitor::tier1::{Tier1Action, Tier1Error, Tier1Evaluator, Tier1Verdict};
use ha_monitor::tier2::{Tier2Error, Tier2Runner, Tier2Verdict};
use regex::Regex;
use serde_json::json;
use tempfile::tempdir;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;

struct StubTier1 {
    verdict: Tier1Verdict,
    seen_contexts: Mutex<Vec<String>>,
}

impl Tier1Evaluator for StubTier1 {
    fn evaluate(
        &self,
        _events: &[SemanticEvent],
        context_summary: &str,
        _recent_episodes: &[String],
        _active_alerts: &[String],
        _recent_clearances: &[String],
    ) -> impl std::future::Future<Output = Result<Tier1Verdict, Tier1Error>> + Send {
        self.seen_contexts
            .lock()
            .unwrap()
            .push(context_summary.to_owned());
        std::future::ready(Ok(self.verdict.clone()))
    }
}

struct AsyncGate {
    flag: Mutex<bool>,
    notify: Notify,
}

impl AsyncGate {
    fn new() -> Self {
        Self {
            flag: Mutex::new(false),
            notify: Notify::new(),
        }
    }

    fn set(&self) {
        *self.flag.lock().unwrap() = true;
        self.notify.notify_waiters();
    }

    async fn wait_timeout(&self, timeout: Duration) -> bool {
        if *self.flag.lock().unwrap() {
            return true;
        }
        let notified = self.notify.notified();
        if *self.flag.lock().unwrap() {
            return true;
        }
        tokio::time::timeout(timeout, notified).await.is_ok()
    }
}

struct BlockingTier2 {
    started: AsyncGate,
    release: AsyncGate,
    calls: Mutex<Vec<String>>,
}

impl Tier2Runner for BlockingTier2 {
    async fn investigate_escalation(
        &self,
        _events: &[SemanticEvent],
        context_summary: &str,
        _tier1_verdict: &Tier1Verdict,
        _recent_episodes: &[String],
    ) -> Result<Tier2Verdict, Tier2Error> {
        self.calls.lock().unwrap().push(context_summary.to_owned());
        self.started.set();
        self.release.wait_timeout(Duration::from_secs(5)).await;
        Ok(Tier2Verdict {
            alert: false,
            severity: "none".to_owned(),
            fingerprint: "benign_test".to_owned(),
            title: "Benign test".to_owned(),
            message: "Cleared.".to_owned(),
            evidence: vec![],
            suggested_baseline_note: "Benign test note".to_owned(),
            proposed_actions: vec![],
            raw_status: "SUCCESS".to_owned(),
            conversation_id: String::new(),
        })
    }

    fn run_deep_audit(
        &self,
        _journal_excerpt: &str,
        _active_alerts: &[String],
    ) -> impl std::future::Future<Output = Result<Tier2Verdict, Tier2Error>> + Send {
        std::future::poll_fn(|_| unreachable!("not used"))
    }

    fn run_baseline_review(
        &self,
        _baseline_text: &str,
        _suggested_notes: &[String],
        _conversation_id: Option<&str>,
        _model: &str,
    ) -> impl std::future::Future<Output = Result<(String, String), Tier2Error>> + Send {
        std::future::poll_fn(|_| unreachable!("not used"))
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn flush_snapshot_nonblocking_tier2_and_inflight_dedup() {
    let tmp = tempdir().unwrap();
    let cfg = MonitorConfig::with_defaults("https://ha.invalid", tmp.path());

    let mut shadow = ShadowState::new();
    shadow.entities.insert(
        "sensor.garage_power_monitor_ct_clamp_11_power".to_owned(),
        EntityState::new("sensor.garage_power_monitor_ct_clamp_11_power", "60.0"),
    );

    let tier1 = StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::Escalate,
            reason: "Test escalation".to_owned(),
            note: "Investigate".to_owned(),
            entities_of_interest: vec!["sensor.garage_power_monitor_ct_clamp_11_power".to_owned()],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    };
    let tier2 = Arc::new(BlockingTier2 {
        started: AsyncGate::new(),
        release: AsyncGate::new(),
        calls: Mutex::new(Vec::new()),
    });
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = Arc::new(AlertManager::new(
        store,
        cfg.suggested_notes_file(),
        cfg.notify_webhook_url_file.clone(),
        Some(cfg.baseline_file()),
        cfg.alert_cooldown_seconds,
        cfg.journal_max_rows,
    ));
    let shared = Arc::new(Mutex::new(SharedEpisodeState::new(
        shadow,
        BenignClearanceTracker::default(),
        5,
    )));
    let sem = Arc::new(Semaphore::new(2));
    let mut tasks = JoinSet::new();

    let ev_non_urgent = SemanticEvent {
        timestamp: 100.0,
        entity_id: "sensor.garage_power_monitor_ct_clamp_11_power".to_owned(),
        friendly_name: "CT Clamp 11".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("8".to_owned()),
        new_state: "200".to_owned(),
        detail: "8.0W -> 200W".to_owned(),
        urgent: false,
        aliases: vec![],
    };

    let flush_snapshot = "Climate: hallway_2_thermostat=heat_cool(hvac_action=heating)";
    shared.lock().unwrap().shadow.entities.insert(
        "sensor.other".to_owned(),
        EntityState::new("sensor.other", "mutated"),
    );

    let mut tasks_ref = Some(&mut tasks);
    process_episode(
        &cfg,
        vec![ev_non_urgent.clone()],
        flush_snapshot.to_owned(),
        &shared,
        &tier1,
        &tier2,
        &alerts,
        100.0,
        Some(&sem),
        &mut tasks_ref,
    )
    .await;
    assert_eq!(tasks.len(), 1);
    let started = tier2.started.wait_timeout(Duration::from_secs(2)).await;
    assert!(started);
    assert_eq!(tier1.seen_contexts.lock().unwrap()[0], flush_snapshot);
    assert_eq!(tier2.calls.lock().unwrap()[0], flush_snapshot);

    // Duplicate non-urgent episode while Tier 2 is in flight is suppressed.
    let mut tasks_ref = Some(&mut tasks);
    process_episode(
        &cfg,
        vec![ev_non_urgent],
        flush_snapshot.to_owned(),
        &shared,
        &tier1,
        &tier2,
        &alerts,
        105.0,
        Some(&sem),
        &mut tasks_ref,
    )
    .await;
    assert_eq!(tasks.len(), 1);
    assert!(
        shared
            .lock()
            .unwrap()
            .recent_episodes
            .iter()
            .any(|s| s == "[suppressed_inflight] Test escalation")
    );

    // Urgent event for the same entity bypasses in-flight suppression.
    let ev_urgent = SemanticEvent {
        timestamp: 106.0,
        entity_id: "sensor.garage_power_monitor_ct_clamp_11_power".to_owned(),
        friendly_name: "CT Clamp 11".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("200".to_owned()),
        new_state: "unavailable".to_owned(),
        detail: "200W -> unavailable".to_owned(),
        urgent: true,
        aliases: vec![],
    };
    let mut tasks_ref = Some(&mut tasks);
    process_episode(
        &cfg,
        vec![ev_urgent],
        flush_snapshot.to_owned(),
        &shared,
        &tier1,
        &tier2,
        &alerts,
        106.0,
        Some(&sem),
        &mut tasks_ref,
    )
    .await;
    assert_eq!(tasks.len(), 2);

    tier2.release.set();
    while let Some(res) = tasks.join_next().await {
        res.unwrap();
    }
    assert!(shared.lock().unwrap().in_flight_entities.is_empty());
    assert_eq!(tier2.calls.lock().unwrap().len(), 2);
    let journal_text = alerts.read_recent_journal(20);
    assert!(journal_text.contains("\"in_flight\":true"));
}

#[tokio::test]
async fn ignore_records_compact_factual_summary_not_tier1_prose() {
    let tmp = tempdir().unwrap();
    let cfg = MonitorConfig::with_defaults("https://ha.invalid", tmp.path());
    let tier1 = StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::Ignore,
            reason: "known pattern during the night when the resident is awake".to_owned(),
            note: String::new(),
            entities_of_interest: vec![],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    };
    let tier2 = Arc::new(BlockingTier2 {
        started: AsyncGate::new(),
        release: AsyncGate::new(),
        calls: Mutex::new(Vec::new()),
    });
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = Arc::new(AlertManager::new(
        store,
        cfg.suggested_notes_file(),
        cfg.notify_webhook_url_file.clone(),
        Some(cfg.baseline_file()),
        cfg.alert_cooldown_seconds,
        cfg.journal_max_rows,
    ));
    let shared = Arc::new(Mutex::new(SharedEpisodeState::new(
        ShadowState::new(),
        BenignClearanceTracker::default(),
        5,
    )));
    let ev = SemanticEvent {
        timestamp: 1_798_361_459.0,
        entity_id: "sensor.garage_power_monitor_ct_clamp_4_power".to_owned(),
        friendly_name: "CT Clamp 4".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("5.0".to_owned()),
        new_state: "45.0".to_owned(),
        detail: "5.0W -> 45W".to_owned(),
        urgent: false,
        aliases: vec![],
    };
    let mut no_tasks = None;
    process_episode(
        &cfg,
        vec![ev],
        "sleep_state=Awake".to_owned(),
        &shared,
        &tier1,
        &tier2,
        &alerts,
        1_798_361_459.0,
        None,
        &mut no_tasks,
    )
    .await;
    let entry = {
        let guard = shared.lock().unwrap();
        assert_eq!(guard.recent_episodes.len(), 1);
        guard.recent_episodes[0].clone()
    };
    let re = Regex::new(
        r"^\[ignore\] \d{2}:\d{2} garage_power_monitor_ct_clamp_4_power \(5\.0W -> 45W\)$",
    )
    .unwrap();
    assert!(re.is_match(&entry), "unexpected entry: {entry}");
    assert!(!entry.contains("during the night"));
    assert!(!entry.contains("awake"));
}

struct StubAuditTier2 {
    seen_excerpts: Mutex<Vec<String>>,
}

impl Tier2Runner for StubAuditTier2 {
    fn investigate_escalation(
        &self,
        _events: &[SemanticEvent],
        _context_summary: &str,
        _tier1_verdict: &Tier1Verdict,
        _recent_episodes: &[String],
    ) -> impl std::future::Future<Output = Result<Tier2Verdict, Tier2Error>> + Send {
        std::future::poll_fn(|_| unreachable!())
    }

    fn run_deep_audit(
        &self,
        journal_excerpt: &str,
        _active_alerts: &[String],
    ) -> impl std::future::Future<Output = Result<Tier2Verdict, Tier2Error>> + Send {
        self.seen_excerpts
            .lock()
            .unwrap()
            .push(journal_excerpt.to_owned());
        std::future::ready(Ok(Tier2Verdict {
            alert: false,
            severity: "none".to_owned(),
            fingerprint: "audit_clean".to_owned(),
            title: "Audit clean".to_owned(),
            message: "All good.".to_owned(),
            evidence: vec![],
            suggested_baseline_note: String::new(),
            proposed_actions: vec![],
            raw_status: "SUCCESS".to_owned(),
            conversation_id: String::new(),
        }))
    }

    fn run_baseline_review(
        &self,
        _baseline_text: &str,
        _suggested_notes: &[String],
        _conversation_id: Option<&str>,
        _model: &str,
    ) -> impl std::future::Future<Output = Result<(String, String), Tier2Error>> + Send {
        std::future::poll_fn(|_| unreachable!())
    }
}

#[tokio::test]
async fn run_audit_uses_compact_journal_summary() {
    let tmp = tempdir().unwrap();
    let cfg = MonitorConfig::with_defaults("https://ha.invalid", tmp.path());
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::new(
        store,
        cfg.suggested_notes_file(),
        cfg.notify_webhook_url_file.clone(),
        Some(cfg.baseline_file()),
        cfg.alert_cooldown_seconds,
        cfg.journal_max_rows,
    );
    let bulk_events: Vec<_> = (0..150)
        .map(|i| {
            json!({
                "entity_id": format!("sensor.bulk_{i}"),
                "kind": "state_change",
                "detail": "z".repeat(100),
            })
        })
        .collect();
    alerts.append_journal(&json!({
        "ts": 1_798_380_000.0,
        "source": "tier1_watch",
        "entities": [],
        "events": bulk_events,
        "reason": "Lots of sensor noise",
        "note": "Review trend",
    }));

    let stub = StubAuditTier2 {
        seen_excerpts: Mutex::new(Vec::new()),
    };
    let rc = run_audit_with(&cfg, &stub, &alerts).await.unwrap();
    assert_eq!(rc, 0);
    let seen = stub.seen_excerpts.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains(&"z".repeat(20)));
    assert!(seen[0].contains("events=150"));
    assert!(seen[0].contains("Lots of sensor noise"));
    drop(seen);
    let journal_raw = alerts.read_recent_journal(10);
    assert!(journal_raw.contains("\"source\":\"deep_audit\""));
    assert!(journal_raw.contains("\"fingerprint\":\"audit_clean\""));
}
