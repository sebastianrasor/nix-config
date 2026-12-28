//! Integration tests for `WatchTracker` persistent and repeated `log_watch` promotion.

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::rules::WatchRules;
use ha_monitor::state::{EntityState, ShadowState};
use ha_monitor::watch_tracker::{PromotionTrigger, WatchTracker};
use tokio::time::Instant;

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

#[tokio::test(start_paused = true)]
async fn watch_promotes_when_state_persists_and_cancels_when_state_changes() {
    let mut shadow = ShadowState::new();
    shadow.insert_entity(EntityState::new("binary_sensor.unknown_door", "on"));
    shadow.insert_entity(EntityState::new("binary_sensor.transient_sensor", "on"));

    let mut tracker = WatchTracker::with_rules(WatchRules {
        persist_promote_seconds: 600.0,
        ..WatchRules::default()
    });
    let t0_mono = Instant::now();
    let t0_wall = ts(1_000);

    let immediate = tracker.record_watch(
        &[
            "binary_sensor.unknown_door".to_owned(),
            "binary_sensor.transient_sensor".to_owned(),
            "binary_sensor.hallucinated_entity".to_owned(),
        ],
        &[],
        &BTreeSet::from(["binary_sensor.unknown_door".to_owned()]),
        "Two unfamiliar sensors active",
        "Watch both",
        &shadow,
        t0_wall,
        t0_mono,
    );
    assert_eq!(immediate, []);
    assert_eq!(tracker.pending_count(), 2);

    // Transient sensor resolves before deadline -> silently cancelled.
    shadow
        .entity_mut("binary_sensor.transient_sensor")
        .unwrap()
        .state = "off".to_owned();
    tracker.on_entity_state_changed("binary_sensor.transient_sensor", "off");
    assert_eq!(tracker.pending_count(), 1);

    // Before deadline: nothing due.
    assert_eq!(
        tracker.drain_due(t0_mono + Duration::from_secs(599), &shadow),
        []
    );

    // At deadline: only the persisted entity promotes.
    let due = tracker.drain_due(t0_mono + Duration::from_secs(600), &shadow);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].entity_id, "binary_sensor.unknown_door");
    assert_eq!(due[0].observed_state, "on");
    assert_eq!(due[0].trigger, PromotionTrigger::Persisted);
    assert!(due[0].urgent);
    assert_eq!(tracker.pending_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn repeated_watches_promote_immediately_and_expire_outside_window() {
    let mut shadow = ShadowState::new();
    shadow.insert_entity(EntityState::new("sensor.flappy_device", "unavailable"));

    let mut tracker = WatchTracker::with_rules(WatchRules {
        persist_promote_seconds: 900.0,
        repeat_window_seconds: 3_600.0,
        repeat_promote_count: 3,
        ..WatchRules::default()
    });
    let mono = Instant::now();

    // Watch #1 at t=1000
    assert_eq!(
        tracker.record_watch(
            &["sensor.flappy_device".to_owned()],
            &[],
            &BTreeSet::new(),
            "Flappy went unavailable",
            "Watch",
            &shadow,
            ts(1_000),
            mono,
        ),
        []
    );
    // Watch #2 after >1h window expires #1, so count resets to 1.
    assert_eq!(
        tracker.record_watch(
            &["sensor.flappy_device".to_owned()],
            &[],
            &BTreeSet::new(),
            "Flappy went unavailable again",
            "Watch",
            &shadow,
            ts(5_000),
            mono,
        ),
        []
    );
    // Watch #3 within window -> count 2, still pending.
    assert_eq!(
        tracker.record_watch(
            &["sensor.flappy_device".to_owned()],
            &[],
            &BTreeSet::new(),
            "Flappy went unavailable 2nd time in window",
            "Watch",
            &shadow,
            ts(5_600),
            mono,
        ),
        []
    );
    // Watch #4 within window -> hits 3 -> immediate promotion.
    let promoted = tracker.record_watch(
        &["sensor.flappy_device".to_owned()],
        &[],
        &BTreeSet::new(),
        "Flappy went unavailable 3rd time in window",
        "Watch",
        &shadow,
        ts(6_200),
        mono,
    );
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].entity_id, "sensor.flappy_device");
    assert_eq!(promoted[0].trigger, PromotionTrigger::Repeated { count: 3 });
    assert_eq!(tracker.pending_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn active_watch_summaries_dedup_cap_and_expire_and_reconcile_drops_resolved() {
    let mut shadow = ShadowState::new();
    shadow.insert_entity(EntityState::new("binary_sensor.a", "on"));
    shadow.insert_entity(EntityState::new("binary_sensor.b", "on"));
    shadow.insert_entity(EntityState::new("binary_sensor.c", "on"));

    let mut tracker = WatchTracker::with_rules(WatchRules {
        active_context_ttl_seconds: 1_800.0,
        max_active_context: 2,
        ..WatchRules::default()
    });
    let mono = Instant::now();

    for (eid, reason, t) in [
        ("binary_sensor.a", "Watch A", ts(100)),
        ("binary_sensor.b", "Watch B", ts(200)),
        ("binary_sensor.c", "Watch C", ts(300)),
    ] {
        let _ = tracker.record_watch(
            &[eid.to_owned()],
            &[],
            &BTreeSet::new(),
            reason,
            "",
            &shadow,
            t,
            mono,
        );
    }
    // Capped to 2 newest summaries.
    assert_eq!(
        tracker.active_summaries(ts(400)),
        vec!["[log_watch] Watch B", "[log_watch] Watch C"]
    );
    // Expired past TTL.
    assert_eq!(tracker.active_summaries(ts(2_200)), [] as [String; 0]);

    // Reconcile drops entities whose state changed during a reconnect.
    shadow.entity_mut("binary_sensor.a").unwrap().state = "off".to_owned();
    tracker.reconcile_with_shadow(&shadow);
    assert_eq!(tracker.pending_count(), 2);

    // clear_entities drops both pending and repeat state.
    tracker.clear_entities(&["binary_sensor.b".to_owned(), "binary_sensor.c".to_owned()]);
    assert_eq!(tracker.pending_count(), 0);
}
