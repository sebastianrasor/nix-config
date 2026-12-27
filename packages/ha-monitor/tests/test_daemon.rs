//! Integration tests for the Tokio state-engine actor, Tier-2 decoupling, and live audit context.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::alerts::AlertManager;
use ha_monitor::coalescer::EpisodeCoalescer;
use ha_monitor::config::MonitorConfig;
use ha_monitor::daemon::{EpisodeProcessor, FlushedEpisode, StateEngine, run_audit_with};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::journal::{JournalEntry, JournalEventRef};
use ha_monitor::ops::LiveAuditContext;
use ha_monitor::state::{EntitiesEvent, EntityState, ShadowState};
use ha_monitor::storage::MonitorStore;
use ha_monitor::tier1::{Tier1Action, Tier1Error, Tier1Evaluator, Tier1Verdict};
use ha_monitor::tier2::{Tier2Error, Tier2Runner, Tier2Verdict};
use ha_monitor::ws_client::SyncPhase;
use ha_monitor::{Severity, build_http_client};
use regex::Regex;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinSet;
use url::Url;

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn ev(val: Value) -> EntitiesEvent {
    serde_json::from_value(val).unwrap()
}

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
            severity: Severity::None,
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
        _live_context: Option<&LiveAuditContext>,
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

fn test_config(dir: &std::path::Path) -> MonitorConfig {
    MonitorConfig::with_defaults(Url::parse("https://ha.invalid").unwrap(), dir)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end multi-step actor and Tier-2 dedup test"
)]
async fn flush_snapshot_nonblocking_tier2_and_inflight_dedup() {
    let tmp = tempdir().unwrap();
    let cfg = Arc::new(test_config(tmp.path()));

    let mut shadow = ShadowState::new();
    shadow.insert_entity(EntityState::new(
        "sensor.garage_power_monitor_ct_clamp_11_power",
        "60.0",
    ));

    let tier1 = Arc::new(StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::Escalate,
            reason: "Test escalation".to_owned(),
            note: "Investigate".to_owned(),
            entities_of_interest: vec!["sensor.garage_power_monitor_ct_clamp_11_power".to_owned()],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    });
    let tier2 = Arc::new(BlockingTier2 {
        started: AsyncGate::new(),
        release: AsyncGate::new(),
        calls: Mutex::new(Vec::new()),
    });
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());

    let (stop_tx, stop_rx) = watch::channel(false);
    let (_ws_tx, ws_rx) = watch::channel(true);
    let engine = StateEngine::new(alerts.clone(), ws_rx).with_shadow(shadow);
    let (handle, _ep_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    let processor = EpisodeProcessor::new(
        Arc::clone(&cfg),
        handle.clone(),
        Arc::clone(&tier1),
        Arc::clone(&tier2),
        alerts.clone(),
        Some(Arc::new(Semaphore::new(2))),
    );
    let mut tasks = JoinSet::new();

    let ev_non_urgent = SemanticEvent {
        timestamp: ts(100),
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

    processor
        .process_episode(
            FlushedEpisode {
                events: vec![ev_non_urgent.clone()],
                context_summary: flush_snapshot.to_owned(),
                flush_ts: ts(100),
            },
            Some(&mut tasks),
        )
        .await;
    assert_eq!(tasks.len(), 1);
    assert!(tier2.started.wait_timeout(Duration::from_secs(2)).await);
    assert_eq!(tier1.seen_contexts.lock().unwrap()[0], flush_snapshot);
    assert_eq!(tier2.calls.lock().unwrap()[0], flush_snapshot);

    // Duplicate non-urgent episode while Tier 2 is in flight is suppressed.
    processor
        .process_episode(
            FlushedEpisode {
                events: vec![ev_non_urgent],
                context_summary: flush_snapshot.to_owned(),
                flush_ts: ts(105),
            },
            Some(&mut tasks),
        )
        .await;
    assert_eq!(tasks.len(), 1);
    let ctx = handle.tier1_context(ts(105)).await.unwrap();
    assert!(
        ctx.recent_episodes
            .iter()
            .any(|s| s == "[suppressed_inflight] Test escalation")
    );

    // Urgent event for the same entity bypasses in-flight suppression.
    let ev_urgent = SemanticEvent {
        timestamp: ts(106),
        entity_id: "sensor.garage_power_monitor_ct_clamp_11_power".to_owned(),
        friendly_name: "CT Clamp 11".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("200".to_owned()),
        new_state: "unavailable".to_owned(),
        detail: "200W -> unavailable".to_owned(),
        urgent: true,
        aliases: vec![],
    };
    processor
        .process_episode(
            FlushedEpisode {
                events: vec![ev_urgent],
                context_summary: flush_snapshot.to_owned(),
                flush_ts: ts(106),
            },
            Some(&mut tasks),
        )
        .await;
    assert_eq!(tasks.len(), 2);

    tier2.release.set();
    while let Some(res) = tasks.join_next().await {
        res.unwrap();
    }

    // Verify benign clearance used injected flush_ts (106s) rather than wall-clock time
    // before daemon_status() calls active_notes(Utc::now()) and prunes 1970 timestamps.
    let active_at_120 = handle.tier1_context(ts(120)).await.unwrap();
    assert_eq!(active_at_120.cleared_notes, vec!["Benign test note"]);
    let expired_later = handle
        .tier1_context(ts(106) + cfg.tier2_clearance_ttl + Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(expired_later.cleared_notes, [] as [String; 0]);

    // Query live status from actor and confirm in-flight count drained to zero.
    let status = handle.daemon_status().await.unwrap();
    assert_eq!(status.in_flight_tier2, 0);
    assert_eq!(status.tier1_counts.escalate, 2);
    assert_eq!(status.tier1_counts.suppressed_inflight, 1);
    assert_eq!(tier2.calls.lock().unwrap().len(), 2);
    let journal_text = alerts.read_recent_journal(20);
    assert!(journal_text.contains("\"in_flight\":true"));

    let _ = stop_tx.send(true);
    let final_engine = engine_task.await.unwrap();
    assert!(final_engine.in_flight_is_empty());
}

#[tokio::test]
async fn ignore_records_compact_factual_summary_not_tier1_prose() {
    let tmp = tempdir().unwrap();
    let cfg = Arc::new(test_config(tmp.path()));
    let tier1 = Arc::new(StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::Ignore,
            reason: "known pattern during the night when the resident is awake".to_owned(),
            note: String::new(),
            entities_of_interest: vec![],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    });
    let tier2 = Arc::new(BlockingTier2 {
        started: AsyncGate::new(),
        release: AsyncGate::new(),
        calls: Mutex::new(Vec::new()),
    });
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (_ws_tx, ws_rx) = watch::channel(true);
    let engine = StateEngine::new(alerts.clone(), ws_rx);
    let (handle, _ep_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    let processor = EpisodeProcessor::new(cfg, handle.clone(), tier1, tier2, alerts, None);
    let ev = SemanticEvent {
        timestamp: ts(1_798_361_459),
        entity_id: "sensor.garage_power_monitor_ct_clamp_4_power".to_owned(),
        friendly_name: "CT Clamp 4".to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("5.0".to_owned()),
        new_state: "45.0".to_owned(),
        detail: "5.0W -> 45W".to_owned(),
        urgent: false,
        aliases: vec![],
    };
    processor
        .process_episode(
            FlushedEpisode {
                events: vec![ev],
                context_summary: "sleep_state=Awake".to_owned(),
                flush_ts: ts(1_798_361_459),
            },
            None,
        )
        .await;

    let ctx = handle.tier1_context(ts(1_798_361_459)).await.unwrap();
    assert_eq!(ctx.recent_episodes.len(), 1);
    let entry = &ctx.recent_episodes[0];
    let re = Regex::new(
        r"^\[ignore\] \d{2}:\d{2} garage_power_monitor_ct_clamp_4_power \(5\.0W -> 45W\)$",
    )
    .unwrap();
    assert!(re.is_match(entry), "unexpected entry: {entry}");
    assert!(!entry.contains("during the night"));
    assert!(!entry.contains("awake"));

    let _ = stop_tx.send(true);
    engine_task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn state_engine_flushes_at_exact_coalescer_deadline_without_polling() {
    let tmp = tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (_ws_tx, ws_rx) = watch::channel(true);
    let engine = StateEngine::new(alerts, ws_rx).with_coalescer(EpisodeCoalescer::new(
        Duration::from_secs(15),
        Duration::from_secs(45),
        Duration::from_secs(3),
    ));
    let (handle, mut ep_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    // Initial sync seeds shadow state without flushing.
    handle.try_send_ws_event(
        ev(json!({
            "a": {
                "lock.back_door": {"s": "locked", "a": {"friendly_name": "Back Door"}, "lc": 100.0},
                "input_select.sleep_state": {"s": "Asleep", "a": {}, "lc": 100.0},
            }
        })),
        SyncPhase::Initial,
    );
    // Urgent lock unlock while Asleep flushes at the 3s urgent deadline.
    handle.try_send_ws_event(
        ev(json!({
            "c": {
                "lock.back_door": {"+": {"s": "unlocked", "lc": 101.0}}
            }
        })),
        SyncPhase::Live,
    );

    let batch = ep_rx.recv().await.unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].entity_id, "lock.back_door");
    assert!(batch.events[0].urgent);
    assert!(batch.context_summary.contains("sleep_state=Asleep"));

    let _ = stop_tx.send(true);
    engine_task.await.unwrap();
}

struct StubAuditTier2 {
    seen_excerpts: Mutex<Vec<String>>,
    seen_live: Mutex<Vec<Option<LiveAuditContext>>>,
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
        live_context: Option<&LiveAuditContext>,
    ) -> impl std::future::Future<Output = Result<Tier2Verdict, Tier2Error>> + Send {
        self.seen_excerpts
            .lock()
            .unwrap()
            .push(journal_excerpt.to_owned());
        self.seen_live.lock().unwrap().push(live_context.cloned());
        std::future::ready(Ok(Tier2Verdict {
            alert: false,
            severity: Severity::None,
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
    let cfg = test_config(tmp.path());
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let bulk_ids: Vec<String> = (0..150).map(|i| format!("sensor.bulk_{i}")).collect();
    let bulk_detail = "z".repeat(100);
    let bulk_events: Vec<JournalEventRef<'_>> = bulk_ids
        .iter()
        .map(|eid| JournalEventRef {
            entity_id: eid.as_str(),
            kind: "state_change",
            detail: &bulk_detail,
        })
        .collect();
    alerts.append_journal_entry(
        ts(1_798_380_000),
        &JournalEntry::Tier1Watch {
            reason: "Lots of sensor noise",
            note: "Review trend",
            entities: &[],
            events: bulk_events,
        },
    );

    let stub = StubAuditTier2 {
        seen_excerpts: Mutex::new(Vec::new()),
        seen_live: Mutex::new(Vec::new()),
    };
    let live = LiveAuditContext {
        ws_connected: true,
        entity_count: 100,
        context_summary: "Household: sebastian=home".to_owned(),
        active_clearances: vec![],
    };
    run_audit_with(&cfg, &stub, &alerts, Some(&live))
        .await
        .unwrap();
    let seen = stub.seen_excerpts.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains(&"z".repeat(20)));
    assert!(seen[0].contains("events=150"));
    assert!(seen[0].contains("Lots of sensor noise"));
    drop(seen);
    assert_eq!(stub.seen_live.lock().unwrap()[0], Some(live));
    let journal_raw = alerts.read_recent_journal(10);
    assert!(journal_raw.contains("\"source\":\"deep_audit\""));
    assert!(journal_raw.contains("\"fingerprint\":\"audit_clean\""));
}
