//! Episode coalescer turning bursts of events into compact chronological batches.

use std::time::Duration;

use tokio::time::Instant;

use crate::filter::SemanticEvent;

/// Pure monotonic state machine for sliding quiet-window, max-cap, and urgent coalescing.
#[derive(Debug, Clone)]
pub struct EpisodeCoalescer {
    pub quiet: Duration,
    pub max_window: Duration,
    pub urgent_flush: Duration,
    buffer: Vec<SemanticEvent>,
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    urgent_deadline: Option<Instant>,
}

impl Default for EpisodeCoalescer {
    fn default() -> Self {
        Self::new(
            Duration::from_secs(15),
            Duration::from_secs(45),
            Duration::from_secs(3),
        )
    }
}

impl EpisodeCoalescer {
    #[must_use]
    pub const fn new(quiet: Duration, max_window: Duration, urgent_flush: Duration) -> Self {
        Self {
            quiet,
            max_window,
            urgent_flush,
            buffer: Vec::new(),
            first_at: None,
            last_at: None,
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

    pub fn add(&mut self, event: SemanticEvent, now: Instant) {
        if self.buffer.is_empty() {
            self.first_at = Some(now);
        }
        self.last_at = Some(now);
        let is_urgent = event.urgent;
        self.buffer.push(event);
        if is_urgent {
            let candidate = now + self.urgent_flush;
            self.urgent_deadline =
                Some(self.urgent_deadline.map_or(candidate, |d| d.min(candidate)));
        }
    }

    /// Requeue events (e.g., when downstream bounded channel is saturated), capping total retained
    /// events at `max_retained` by keeping the newest ones.
    pub fn requeue_bounded(
        &mut self,
        events: Vec<SemanticEvent>,
        now: Instant,
        max_retained: usize,
    ) {
        for ev in events {
            self.add(ev, now);
        }
        if self.buffer.len() > max_retained {
            let drop_count = self.buffer.len() - max_retained;
            self.buffer.drain(0..drop_count);
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.buffer.is_empty() {
            return None;
        }
        let base = (self.last_at? + self.quiet).min(self.first_at? + self.max_window);
        Some(self.urgent_deadline.map_or(base, |u| base.min(u)))
    }

    #[must_use]
    pub fn should_flush(&self, now: Instant) -> bool {
        self.next_deadline().is_some_and(|deadline| now >= deadline)
    }

    pub fn flush(&mut self) -> Vec<SemanticEvent> {
        let mut events = std::mem::take(&mut self.buffer);
        events.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
        self.first_at = None;
        self.last_at = None;
        self.urgent_deadline = None;
        events
    }
}
