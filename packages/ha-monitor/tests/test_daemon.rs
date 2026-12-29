//! Integration tests for the Tokio state-engine actor, Tier-2 decoupling, and live audit context.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::alerts::AlertManager;
use ha_monitor::coalescer::EpisodeCoalescer;
use ha_monitor::config::MonitorConfig;
use ha_monitor::daemon::{
    CompletionClock, EpisodeProcessor, FlushedEpisode, StateEngine, WorkerItem, run_audit_with,
    run_baseline_review_with,
};
use ha_monitor::filter::{EventKind, SemanticEvent};
use ha_monitor::journal::{JournalEntry, JournalEventRef};
use ha_monitor::ops::LiveAuditContext;
use ha_monitor::rules::WatchRules;
use ha_monitor::state::{EntitiesEvent, EntityState, ShadowState};
use ha_monitor::storage::MonitorStore;
use ha_monitor::tier1::{Tier1Action, Tier1Error, Tier1Evaluator, Tier1Verdict};
use ha_monitor::tier2::{ProposedAction, Tier2Error, Tier2Runner, Tier2Verdict};
use ha_monitor::watch_tracker::WatchTracker;
use ha_monitor::ws_client::SyncPhase;
use ha_monitor::{Severity, build_http_client};
use regex::Regex;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinSet;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
            summary: String::new(),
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

    fn post_audit_followup(
        &self,
        _verdict: &Tier2Verdict,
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
        Some(Semaphore::new(2)),
    )
    .with_completion_clock(CompletionClock::FlushTimestamp);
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

    let WorkerItem::Episode(batch) = ep_rx.recv().await.unwrap() else {
        panic!("expected coalesced Episode item");
    };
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
            summary: String::new(),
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

    fn post_audit_followup(
        &self,
        _verdict: &Tier2Verdict,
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
        valid_entities: std::collections::BTreeSet::new(),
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

struct RollingAuditTier2 {
    verdict: Mutex<Tier2Verdict>,
    seen_resume_ids: Mutex<Vec<Option<String>>>,
    next_followup_id: String,
}

impl Tier2Runner for RollingAuditTier2 {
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
        _journal_excerpt: &str,
        _active_alerts: &[String],
        _live_context: Option<&LiveAuditContext>,
    ) -> impl std::future::Future<Output = Result<Tier2Verdict, Tier2Error>> + Send {
        std::future::ready(Ok(self.verdict.lock().unwrap().clone()))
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

    fn post_audit_followup(
        &self,
        _verdict: &Tier2Verdict,
        conversation_id: Option<&str>,
        _model: &str,
    ) -> impl std::future::Future<Output = Result<(String, String), Tier2Error>> + Send {
        self.seen_resume_ids
            .lock()
            .unwrap()
            .push(conversation_id.map(str::to_owned));
        std::future::ready(Ok((
            self.next_followup_id.clone(),
            "Posted audit findings.".to_owned(),
        )))
    }
}

#[tokio::test]
async fn run_audit_posts_to_rolling_followup_thread_without_ha_webhook() {
    let tmp = tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    cfg.agy_project = Some("workspace".to_owned());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhook/audit"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    std::fs::create_dir_all(cfg.notify_webhook_url_file.parent().unwrap()).unwrap();
    std::fs::write(
        &cfg.notify_webhook_url_file,
        format!("{}/api/webhook/audit\n", server.uri()),
    )
    .unwrap();

    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let live = LiveAuditContext {
        ws_connected: true,
        entity_count: 1,
        context_summary: "Household: sebastian=home".to_owned(),
        active_clearances: vec![],
        valid_entities: std::collections::BTreeSet::from(["cover.garage_door".to_owned()]),
    };
    let stub = RollingAuditTier2 {
        verdict: Mutex::new(Tier2Verdict {
            alert: true,
            severity: Severity::Warning,
            fingerprint: "deep_audit_2026_12_29".to_owned(),
            title: "Daily Deep Audit".to_owned(),
            summary: "Mini fridge 0W; vacuum stalled.".to_owned(),
            message: "1. Mini fridge at 0W.\n2. Vacuum stalled.".to_owned(),
            evidence: vec!["sensor.bedroom_2_mini_fridge_plug_power=0.0".to_owned()],
            suggested_baseline_note: "Review mini fridge baseline.".to_owned(),
            proposed_actions: vec![ProposedAction {
                title: "Close Garage".to_owned(),
                service: "cover.close_cover".to_owned(),
                entity_id: "cover.garage_door".to_owned(),
            }],
            raw_status: "SUCCESS".to_owned(),
            conversation_id: String::new(),
        }),
        seen_resume_ids: Mutex::new(Vec::new()),
        next_followup_id: "rolling-audit-1".to_owned(),
    };

    // First actionable audit creates the rolling thread without posting to HA webhook.
    run_audit_with(&cfg, &stub, &alerts, Some(&live))
        .await
        .unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(*stub.seen_resume_ids.lock().unwrap(), vec![None]);
    assert_eq!(
        std::fs::read_to_string(cfg.audit_followup_conversation_id_file())
            .unwrap()
            .trim(),
        "rolling-audit-1"
    );
    assert_eq!(alerts.audit_followup_conversation_project(), "workspace");
    assert_eq!(
        alerts.read_suggested_notes(),
        vec!["- `deep_audit_2026_12_29`: Review mini fridge baseline."]
    );

    // Repeat with the same fingerprint within cooldown does not duplicate into the rolling thread.
    run_audit_with(&cfg, &stub, &alerts, Some(&live))
        .await
        .unwrap();
    assert_eq!(stub.seen_resume_ids.lock().unwrap().len(), 1);

    // A new fingerprint resumes the saved rolling thread ID.
    stub.verdict.lock().unwrap().fingerprint = "deep_audit_2026_12_30".to_owned();
    run_audit_with(&cfg, &stub, &alerts, Some(&live))
        .await
        .unwrap();
    assert_eq!(
        *stub.seen_resume_ids.lock().unwrap(),
        vec![None, Some("rolling-audit-1".to_owned())]
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn backpressure_closed_worker_supervisor_and_no_starvation() {
    use ha_monitor::daemon::{DaemonError, supervise_tasks};

    // H-6: send_ws_event delivers 300 events (> 256 channel capacity) without dropping Initial.
    let tmp = tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (_ws_tx, ws_rx) = watch::channel(true);
    let engine = StateEngine::new(alerts, ws_rx).with_coalescer(EpisodeCoalescer::new(
        Duration::from_millis(50),
        Duration::from_millis(100),
        Duration::from_millis(50),
    ));
    let (handle, ep_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    assert!(
        handle
            .send_ws_event(
                ev(json!({"a": {"sensor.init": {"s": "0", "lc": 100.0}}})),
                SyncPhase::Initial,
            )
            .await
    );
    for idx in 1..=300 {
        let eid = format!("binary_sensor.evt_{idx}");
        assert!(
            handle
                .send_ws_event(
                    ev(json!({"a": {eid: {"s": "off", "lc": 100.0}}})),
                    SyncPhase::Live,
                )
                .await
        );
    }
    let status = handle.daemon_status().await.unwrap();
    assert_eq!(status.entity_count, 301);

    // H-7 & H-8: dropping episode_rx stops the engine promptly on flush even with continuous traffic.
    drop(ep_rx);
    assert!(
        handle
            .send_ws_event(
                ev(json!({"c": {"binary_sensor.evt_1": {"+": {"s": "on", "lc": 101.0}}}})),
                SyncPhase::Live,
            )
            .await
    );
    let flood_handle = handle.clone();
    let flood_task = tokio::spawn(async move {
        for _ in 0..500 {
            if !flood_handle
                .send_ws_event(ev(json!({})), SyncPhase::Live)
                .await
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), engine_task)
        .await
        .expect("engine should exit promptly when episode worker channel closes")
        .unwrap();
    flood_task.abort();
    let _ = stop_tx.send(true);

    // H-8: supervise_tasks propagates panics and unexpected early exits, setting stop_tx = true.
    let (sup_stop_tx, _sup_stop_rx) = watch::channel(false);
    let mut panic_set = JoinSet::new();
    let panicker = tokio::spawn(async { panic!("boom") });
    panic_set.spawn(async move { panicker.await.map(|()| "worker") });
    let err = supervise_tasks(panic_set, &sup_stop_tx, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(err, DaemonError::TaskFailed(msg) if msg.contains("panicked")));
    assert!(*sup_stop_tx.borrow());

    let (sup_stop_tx2, _sup_stop_rx2) = watch::channel(false);
    let mut exit_set = JoinSet::new();
    let quitter = tokio::spawn(async {});
    exit_set.spawn(async move { quitter.await.map(|()| "ws") });
    let err2 = supervise_tasks(exit_set, &sup_stop_tx2, Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(matches!(err2, DaemonError::TaskFailed(msg) if msg.contains("exited unexpectedly")));
    assert!(*sup_stop_tx2.borrow());
}

#[tokio::test]
async fn benign_clearance_ignores_unrelated_entities_of_interest() {
    let tmp = tempdir().unwrap();
    let cfg = Arc::new(test_config(tmp.path()));
    let mut shadow = ShadowState::new();
    shadow.insert_entity(EntityState::new("sensor.event_ent", "10"));
    shadow.insert_entity(EntityState::new("sensor.unrelated_ent", "20"));

    let tier1 = Arc::new(StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::Escalate,
            reason: "Escalate event_ent".to_owned(),
            note: "Check".to_owned(),
            entities_of_interest: vec![
                "sensor.event_ent".to_owned(),
                "sensor.unrelated_ent".to_owned(),
            ],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    });
    let tier2 = Arc::new(BlockingTier2 {
        started: AsyncGate::new(),
        release: AsyncGate::new(),
        calls: Mutex::new(Vec::new()),
    });
    tier2.release.set();
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (_ws_tx, ws_rx) = watch::channel(true);
    let engine = StateEngine::new(alerts.clone(), ws_rx).with_shadow(shadow);
    let (handle, _ep_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    let processor = EpisodeProcessor::new(
        Arc::clone(&cfg),
        handle.clone(),
        tier1,
        tier2,
        alerts.clone(),
        None,
    )
    .with_completion_clock(CompletionClock::FlushTimestamp);
    processor
        .process_episode(
            FlushedEpisode {
                events: vec![SemanticEvent {
                    timestamp: ts(100),
                    entity_id: "sensor.event_ent".to_owned(),
                    friendly_name: "Event".to_owned(),
                    kind: EventKind::StateChange,
                    old_state: Some("0".to_owned()),
                    new_state: "10".to_owned(),
                    detail: "0 -> 10".to_owned(),
                    urgent: false,
                    aliases: vec![],
                }],
                context_summary: "ok".to_owned(),
                flush_ts: ts(100),
            },
            None,
        )
        .await;

    // sensor.event_ent is cleared; unrelated entities_of_interest entry is NOT suppressed.
    let admitted = handle
        .admit_escalation(
            false,
            vec!["sensor.unrelated_ent".to_owned()],
            "Unrelated".to_owned(),
            ts(120),
        )
        .await
        .unwrap();
    assert!(matches!(
        admitted,
        ha_monitor::daemon::EscalationAdmission::Admitted { .. }
    ));
    let _ = stop_tx.send(true);
    engine_task.await.unwrap();
}

#[tokio::test]
async fn run_audit_rolls_over_followup_thread_on_project_change() {
    let tmp = tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    cfg.agy_project = Some("workspace".to_owned());
    std::fs::create_dir_all(cfg.data_dir()).unwrap();
    std::fs::write(cfg.audit_followup_conversation_id_file(), "old-audit-id\n").unwrap();

    let alerts = AlertManager::from_config(
        &cfg,
        MonitorStore::open(cfg.db_file()).unwrap(),
        build_http_client().unwrap(),
    );
    let stub = RollingAuditTier2 {
        verdict: Mutex::new(Tier2Verdict {
            alert: true,
            severity: Severity::Warning,
            fingerprint: "audit_rollover_check".to_owned(),
            title: "Check rollover".to_owned(),
            summary: "One issue".to_owned(),
            message: "Details".to_owned(),
            evidence: vec![],
            suggested_baseline_note: String::new(),
            proposed_actions: vec![],
            raw_status: "SUCCESS".to_owned(),
            conversation_id: String::new(),
        }),
        seen_resume_ids: Mutex::new(Vec::new()),
        next_followup_id: "new-project-audit-id".to_owned(),
    };

    run_audit_with(&cfg, &stub, &alerts, None).await.unwrap();
    assert_eq!(*stub.seen_resume_ids.lock().unwrap(), vec![None]);
    assert_eq!(
        std::fs::read_to_string(cfg.audit_followup_conversation_id_file())
            .unwrap()
            .trim(),
        "new-project-audit-id"
    );
    assert_eq!(alerts.audit_followup_conversation_project(), "workspace");
}

#[tokio::test]
async fn run_baseline_review_leaves_hash_unrecorded_when_nudge_fails() {
    use std::os::unix::fs::PermissionsExt;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let tmp = tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let fake_agy = tmp.path().join("fake-agy.sh");
    std::fs::write(
        &fake_agy,
        "#!/bin/sh\nprintf '%s\\n' '{\"status\":\"SUCCESS\",\"conversation_id\":\"cur-1\",\"response\":\"ok\"}'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_agy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_agy, perms).unwrap();

    let webhook = tmp.path().join("hook");
    std::fs::write(&webhook, format!("{}/hook\n", server.uri())).unwrap();
    let cfg = MonitorConfig {
        agy_bin: fake_agy,
        notify_webhook_url_file: webhook,
        ..test_config(tmp.path())
    };
    std::fs::create_dir_all(cfg.workspace_dir()).unwrap();
    let alerts = AlertManager::from_config(
        &cfg,
        MonitorStore::open(cfg.db_file()).unwrap(),
        build_http_client().unwrap(),
    );
    assert!(alerts.record_baseline_note("CT 4 cycles normally", "ct4_ok"));
    ha_monitor::daemon::run_baseline_review(&cfg, false)
        .await
        .unwrap();
    assert_eq!(alerts.last_reviewed_notes_hash(), "");
}

struct StubCuratorTier2 {
    seen_conv_ids: Mutex<Vec<Option<String>>>,
}

impl Tier2Runner for StubCuratorTier2 {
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
        _journal_excerpt: &str,
        _active_alerts: &[String],
        _live_context: Option<&LiveAuditContext>,
    ) -> impl std::future::Future<Output = Result<Tier2Verdict, Tier2Error>> + Send {
        std::future::poll_fn(|_| unreachable!())
    }

    fn run_baseline_review(
        &self,
        _baseline_text: &str,
        _suggested_notes: &[String],
        conversation_id: Option<&str>,
        _model: &str,
    ) -> impl std::future::Future<Output = Result<(String, String), Tier2Error>> + Send {
        self.seen_conv_ids
            .lock()
            .unwrap()
            .push(conversation_id.map(str::to_owned));
        std::future::ready(Ok((
            "workspace-curator-1".to_owned(),
            "1. Proposed rule".to_owned(),
        )))
    }

    fn post_audit_followup(
        &self,
        _verdict: &Tier2Verdict,
        _conversation_id: Option<&str>,
        _model: &str,
    ) -> impl std::future::Future<Output = Result<(String, String), Tier2Error>> + Send {
        std::future::poll_fn(|_| unreachable!())
    }
}

#[tokio::test]
async fn run_baseline_review_rolls_over_curator_on_project_change() {
    let tmp = tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    cfg.agy_project = Some("workspace".to_owned());

    std::fs::create_dir_all(cfg.data_dir()).unwrap();
    std::fs::write(
        cfg.suggested_notes_file(),
        "# Suggested Baseline Notes\n\n- `fp1`: sample note\n",
    )
    .unwrap();
    std::fs::write(cfg.curator_conversation_id_file(), "legacy-curator-id\n").unwrap();

    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let stub = StubCuratorTier2 {
        seen_conv_ids: Mutex::new(Vec::new()),
    };

    // Existing curator ID came from legacy "" project, so first run starts fresh in "workspace".
    run_baseline_review_with(&cfg, &stub, &alerts, false)
        .await
        .unwrap();
    assert_eq!(*stub.seen_conv_ids.lock().unwrap(), vec![None]);
    assert_eq!(
        std::fs::read_to_string(cfg.curator_conversation_id_file())
            .unwrap()
            .trim(),
        "workspace-curator-1"
    );
    assert_eq!(alerts.curator_conversation_project(), "workspace");

    // Subsequent review with matching project resumes the newly persisted curator conversation.
    run_baseline_review_with(&cfg, &stub, &alerts, true)
        .await
        .unwrap();
    assert_eq!(
        *stub.seen_conv_ids.lock().unwrap(),
        vec![None, Some("workspace-curator-1".to_owned())]
    );
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end watch persistence, ignore-eviction immunity, and Tier-2 promotion test"
)]
async fn log_watch_persisting_auto_promotes_and_survives_ignore_eviction() {
    let tmp = tempdir().unwrap();
    let cfg = Arc::new(test_config(tmp.path()));
    let mut shadow = ShadowState::new();
    shadow.insert_entity(EntityState::new("binary_sensor.unfamiliar_door", "on"));

    let tier1 = Arc::new(StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::LogWatch,
            reason: "Door open for 12 minutes".to_owned(),
            note: "Keep an eye on it".to_owned(),
            entities_of_interest: vec!["binary_sensor.unfamiliar_door".to_owned()],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    });
    let tier2 = Arc::new(BlockingTier2 {
        started: AsyncGate::new(),
        release: AsyncGate::new(),
        calls: Mutex::new(Vec::new()),
    });
    tier2.release.set();
    let store = MonitorStore::open(cfg.db_file()).unwrap();
    let alerts = AlertManager::from_config(&cfg, store, build_http_client().unwrap());
    let (stop_tx, stop_rx) = watch::channel(false);
    let (_ws_tx, ws_rx) = watch::channel(true);
    let engine = StateEngine::new(alerts.clone(), ws_rx)
        .with_shadow(shadow)
        .with_watch_tracker(WatchTracker::with_rules(WatchRules {
            persist_promote_seconds: 60.0,
            ..WatchRules::default()
        }));
    let (handle, mut item_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    let processor = EpisodeProcessor::new(
        Arc::clone(&cfg),
        handle.clone(),
        Arc::clone(&tier1),
        Arc::clone(&tier2),
        alerts.clone(),
        None,
    )
    .with_completion_clock(CompletionClock::FlushTimestamp);

    // Tier 1 emits log_watch on the unfamiliar entity.
    let now = Utc::now();
    processor
        .process_episode(
            FlushedEpisode {
                events: vec![SemanticEvent {
                    timestamp: now,
                    entity_id: "binary_sensor.unfamiliar_door".to_owned(),
                    friendly_name: "Unfamiliar Door".to_owned(),
                    kind: EventKind::DwellExceeded,
                    old_state: Some("on".to_owned()),
                    new_state: "on".to_owned(),
                    detail: "open for 12 min".to_owned(),
                    urgent: true,
                    aliases: vec![],
                }],
                context_summary: "sleep_state=Awake".to_owned(),
                flush_ts: now,
            },
            None,
        )
        .await;
    assert_eq!(tier2.calls.lock().unwrap().len(), 0);

    // 6 unrelated [ignore] episodes do NOT evict the active [log_watch] from Tier-1 context.
    let ignore_t1 = Arc::new(StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::Ignore,
            reason: "routine".to_owned(),
            note: String::new(),
            entities_of_interest: vec![],
            raw_content: String::new(),
        },
        seen_contexts: Mutex::new(Vec::new()),
    });
    let ignore_proc = EpisodeProcessor::new(
        Arc::clone(&cfg),
        handle.clone(),
        ignore_t1,
        Arc::clone(&tier2),
        alerts.clone(),
        None,
    );
    for i in 0..6 {
        ignore_proc
            .process_episode(
                FlushedEpisode {
                    events: vec![SemanticEvent {
                        timestamp: now,
                        entity_id: format!("binary_sensor.motion_{i}"),
                        friendly_name: "Motion".to_owned(),
                        kind: EventKind::StateChange,
                        old_state: Some("off".to_owned()),
                        new_state: "on".to_owned(),
                        detail: "off -> on".to_owned(),
                        urgent: false,
                        aliases: vec![],
                    }],
                    context_summary: "sleep_state=Awake".to_owned(),
                    flush_ts: now,
                },
                None,
            )
            .await;
    }
    let ctx = handle
        .tier1_context(now + Duration::from_secs(10))
        .await
        .unwrap();
    assert!(
        ctx.recent_episodes
            .iter()
            .any(|s| s == "[log_watch] Door open for 12 minutes"),
        "expected active watch to survive >5 ignore episodes, got: {:?}",
        ctx.recent_episodes
    );

    // Advance virtual clock to the 60s persistence deadline -> engine emits PromotedWatch.
    let promoted = item_rx.recv().await.unwrap();
    let WorkerItem::PromotedWatch {
        ref batch,
        ref verdict,
        ..
    } = promoted
    else {
        panic!("expected PromotedWatch item, got: {promoted:?}");
    };
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].kind, EventKind::WatchPersisted);
    assert_eq!(batch.events[0].entity_id, "binary_sensor.unfamiliar_door");
    assert_eq!(verdict.action, Tier1Action::Escalate);
    assert!(verdict.reason.contains("Auto-promoted log_watch"));

    // Worker dispatches promoted watch directly to Tier-2 without re-running Tier-1.
    let t1_calls_before = tier1.seen_contexts.lock().unwrap().len();
    processor.process_item(promoted, None).await;
    assert_eq!(tier1.seen_contexts.lock().unwrap().len(), t1_calls_before);
    assert_eq!(tier2.calls.lock().unwrap().len(), 1);

    let status = handle.daemon_status().await.unwrap();
    assert_eq!(status.tier1_counts.watch_promoted, 1);
    assert_eq!(status.pending_watches, 0);

    let _ = stop_tx.send(true);
    engine_task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn log_watch_cancels_when_entity_resolves_before_deadline() {
    let tmp = tempdir().unwrap();
    let cfg = Arc::new(test_config(tmp.path()));
    let tier1 = Arc::new(StubTier1 {
        verdict: Tier1Verdict {
            action: Tier1Action::LogWatch,
            reason: "Door open for 12 minutes".to_owned(),
            note: "Watch".to_owned(),
            entities_of_interest: vec!["binary_sensor.unfamiliar_door".to_owned()],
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
    let engine = StateEngine::new(alerts.clone(), ws_rx).with_watch_tracker(
        WatchTracker::with_rules(WatchRules {
            persist_promote_seconds: 60.0,
            ..WatchRules::default()
        }),
    );
    let (handle, mut item_rx, engine_task) = engine.spawn(Duration::from_secs(300), stop_rx);

    assert!(
        handle
            .send_ws_event(
                ev(json!({"a": {"binary_sensor.unfamiliar_door": {"s": "on", "lc": 100.0}}})),
                SyncPhase::Initial,
            )
            .await
    );

    let processor = EpisodeProcessor::new(cfg, handle.clone(), tier1, tier2, alerts, None);
    let now = Utc::now();
    processor
        .process_episode(
            FlushedEpisode {
                events: vec![SemanticEvent {
                    timestamp: now,
                    entity_id: "binary_sensor.unfamiliar_door".to_owned(),
                    friendly_name: "Unfamiliar Door".to_owned(),
                    kind: EventKind::DwellExceeded,
                    old_state: Some("on".to_owned()),
                    new_state: "on".to_owned(),
                    detail: "open for 12 min".to_owned(),
                    urgent: true,
                    aliases: vec![],
                }],
                context_summary: "sleep_state=Awake".to_owned(),
                flush_ts: now,
            },
            None,
        )
        .await;

    // Entity resolves to "off" before the 60s deadline -> watch cancels cleanly.
    assert!(
        handle
            .send_ws_event(
                ev(json!({"c": {"binary_sensor.unfamiliar_door": {"+": {"s": "off", "lc": 110.0}}}})),
                SyncPhase::Live,
            )
            .await
    );

    // Drain the coalesced "on -> off" episode, then confirm no PromotedWatch fires past 60s.
    let first = item_rx.recv().await.unwrap();
    assert!(matches!(first, WorkerItem::Episode(_)));
    assert!(
        tokio::time::timeout(Duration::from_secs(90), item_rx.recv())
            .await
            .is_err(),
        "resolved watch should not promote"
    );

    let status = handle.daemon_status().await.unwrap();
    assert_eq!(status.tier1_counts.watch_promoted, 0);
    assert_eq!(status.pending_watches, 0);

    let _ = stop_tx.send(true);
    engine_task.await.unwrap();
}
