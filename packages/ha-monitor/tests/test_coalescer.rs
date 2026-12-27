//! Integration tests for `EpisodeCoalescer`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use ha_monitor::coalescer::EpisodeCoalescer;
use ha_monitor::filter::{EventKind, SemanticEvent};
use tokio::time::Instant;

const fn ts(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn ev(secs: i64, eid: &str, urgent: bool) -> SemanticEvent {
    SemanticEvent {
        timestamp: ts(secs),
        entity_id: eid.to_owned(),
        friendly_name: eid.to_owned(),
        kind: EventKind::StateChange,
        old_state: Some("off".to_owned()),
        new_state: "on".to_owned(),
        detail: "off -> on".to_owned(),
        urgent,
        aliases: vec![],
    }
}

#[test]
fn quiet_window_and_max_cap() {
    let base = Instant::now();
    let mut c = EpisodeCoalescer::new(
        Duration::from_secs(15),
        Duration::from_secs(45),
        Duration::from_secs(3),
    );
    assert!(c.next_deadline().is_none());
    c.add(ev(10, "a", false), base + Duration::from_secs(10));
    assert_eq!(c.next_deadline(), Some(base + Duration::from_secs(25)));
    assert!(!c.should_flush(base + Duration::from_millis(24_900)));
    c.add(ev(20, "b", false), base + Duration::from_secs(20));
    assert_eq!(c.next_deadline(), Some(base + Duration::from_secs(35)));
    c.add(ev(32, "c", false), base + Duration::from_secs(32));
    c.add(ev(44, "d", false), base + Duration::from_secs(44));
    assert_eq!(c.next_deadline(), Some(base + Duration::from_secs(55)));
    assert!(c.should_flush(base + Duration::from_secs(55)));
    let flushed = c.flush();
    let ids: Vec<&str> = flushed.iter().map(|e| e.entity_id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c", "d"]);
    assert_eq!(c.len(), 0);
    assert!(c.is_empty());
}

#[test]
fn urgent_fast_flush_and_chronological_sort() {
    let base = Instant::now();
    let mut c = EpisodeCoalescer::new(
        Duration::from_secs(15),
        Duration::from_secs(45),
        Duration::from_secs(3),
    );
    c.add(ev(100, "late", false), base + Duration::from_secs(100));
    c.add(ev(99, "early", true), base + Duration::from_secs(101));
    assert_eq!(c.next_deadline(), Some(base + Duration::from_secs(104)));
    assert!(!c.should_flush(base + Duration::from_millis(103_500)));
    assert!(c.should_flush(base + Duration::from_secs(104)));
    let flushed = c.flush();
    let ids: Vec<&str> = flushed.iter().map(|e| e.entity_id.as_str()).collect();
    assert_eq!(ids, vec!["early", "late"]);
}

#[test]
fn requeue_bounded_caps_buffer_keeping_newest() {
    let base = Instant::now();
    let mut c = EpisodeCoalescer::default();
    let events = vec![
        ev(1, "a", false),
        ev(2, "b", false),
        ev(3, "c", false),
        ev(4, "d", false),
    ];
    c.requeue_bounded(events, base, 2);
    assert_eq!(c.len(), 2);
    let flushed = c.flush();
    let ids: Vec<&str> = flushed.iter().map(|e| e.entity_id.as_str()).collect();
    assert_eq!(ids, vec!["c", "d"]);
}
