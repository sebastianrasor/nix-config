//! Episode coalescer turning bursts of events into compact chronological batches.

use crate::filter::SemanticEvent;

/// Pure state machine for sliding quiet-window, max-cap, and urgent coalescing.
#[derive(Debug, Clone)]
pub struct EpisodeCoalescer {
    pub quiet_seconds: f64,
    pub max_seconds: f64,
    pub urgent_flush_seconds: f64,
    buffer: Vec<SemanticEvent>,
    first_ts: Option<f64>,
    last_ts: Option<f64>,
    urgent_deadline: Option<f64>,
}

impl Default for EpisodeCoalescer {
    fn default() -> Self {
        Self::new(15.0, 45.0, 3.0)
    }
}

impl EpisodeCoalescer {
    #[must_use]
    pub const fn new(quiet_seconds: f64, max_seconds: f64, urgent_flush_seconds: f64) -> Self {
        Self {
            quiet_seconds,
            max_seconds,
            urgent_flush_seconds,
            buffer: Vec::new(),
            first_ts: None,
            last_ts: None,
            urgent_deadline: None,
        }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.buffer.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn add(&mut self, event: SemanticEvent, now: f64) {
        if self.buffer.is_empty() {
            self.first_ts = Some(now);
        }
        self.last_ts = Some(now);
        let is_urgent = event.urgent;
        self.buffer.push(event);
        if is_urgent {
            let candidate = now + self.urgent_flush_seconds;
            self.urgent_deadline =
                Some(self.urgent_deadline.map_or(candidate, |d| d.min(candidate)));
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<f64> {
        if self.buffer.is_empty() {
            return None;
        }
        let base = (self.last_ts? + self.quiet_seconds).min(self.first_ts? + self.max_seconds);
        Some(self.urgent_deadline.map_or(base, |u| base.min(u)))
    }

    #[must_use]
    pub fn should_flush(&self, now: f64) -> bool {
        self.next_deadline().is_some_and(|deadline| now >= deadline)
    }

    pub fn flush(&mut self, _now: f64) -> Vec<SemanticEvent> {
        let mut events = std::mem::take(&mut self.buffer);
        events.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
        self.first_ts = None;
        self.last_ts = None;
        self.urgent_deadline = None;
        events
    }
}
