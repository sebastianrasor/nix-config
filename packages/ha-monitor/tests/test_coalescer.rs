//! Integration tests for `EpisodeCoalescer`.

use ha_monitor::coalescer::EpisodeCoalescer;
use ha_monitor::filter::{EventKind, SemanticEvent};

fn ev(ts: f64, eid: &str, urgent: bool) -> SemanticEvent {
    SemanticEvent {
        timestamp: ts,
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
    let mut c = EpisodeCoalescer::new(15.0, 45.0, 3.0);
    assert!(c.next_deadline().is_none());
    c.add(ev(10.0, "a", false), 10.0);
    assert_eq!(c.next_deadline(), Some(25.0));
    assert!(!c.should_flush(24.9));
    c.add(ev(20.0, "b", false), 20.0);
    assert_eq!(c.next_deadline(), Some(35.0));
    c.add(ev(32.0, "c", false), 32.0);
    c.add(ev(44.0, "d", false), 44.0);
    assert_eq!(c.next_deadline(), Some(55.0));
    assert!(c.should_flush(55.0));
    let flushed = c.flush(55.0);
    let ids: Vec<&str> = flushed.iter().map(|e| e.entity_id.as_str()).collect();
    assert_eq!(ids, vec!["a", "b", "c", "d"]);
    assert_eq!(c.len(), 0);
    assert!(c.is_empty());
}

#[test]
fn urgent_fast_flush_and_chronological_sort() {
    let mut c = EpisodeCoalescer::new(15.0, 45.0, 3.0);
    c.add(ev(100.0, "late", false), 100.0);
    c.add(ev(99.0, "early", true), 101.0);
    assert_eq!(c.next_deadline(), Some(104.0));
    assert!(!c.should_flush(103.5));
    assert!(c.should_flush(104.0));
    let flushed = c.flush(104.0);
    let ids: Vec<&str> = flushed.iter().map(|e| e.entity_id.as_str()).collect();
    assert_eq!(ids, vec!["early", "late"]);
}
