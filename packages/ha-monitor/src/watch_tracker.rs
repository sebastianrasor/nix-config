//! Persistent and repeated `log_watch` follow-up tracker.
//!
//! Prevents ambiguous or unfamiliar anomalies ("unknown unknowns") graded `log_watch` by Tier 1
//! from stalling silently until the next daily audit:
//! - If a watched entity changes away from its watched state before `persist_promote_seconds`,
//!   the pending watch cancels silently.
//! - If the entity remains stuck in the watched state for `persist_promote_seconds`, or triggers
//!   `repeat_promote_count` watches within `repeat_window_seconds`, it promotes directly to
//!   Tier-2 investigation.
//! - Active watch summaries are retained separately from the short `recent_episodes` ring buffer
//!   so routine `[ignore]` traffic does not wipe Tier 1's memory of what it was watching.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::time::Instant;

use crate::rules::WatchRules;
use crate::state::ShadowState;

/// Reason a previously `log_watch`ed anomaly was automatically promoted to Tier-2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionTrigger {
    /// Watched entity remained unchanged in its watched state past `persist_promote_seconds`.
    Persisted,
    /// Watched entity accumulated `repeat_promote_count` watches within `repeat_window_seconds`.
    Repeated { count: usize },
}

/// A single entity promotion produced by [`WatchTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPromotion {
    pub watch_id: u64,
    pub entity_id: String,
    pub observed_state: String,
    pub reason: String,
    pub note: String,
    pub trigger: PromotionTrigger,
    pub watched_since: DateTime<Utc>,
    pub urgent: bool,
}

#[derive(Debug, Clone)]
struct PendingWatch {
    watch_id: u64,
    observed_state: String,
    reason: String,
    note: String,
    watched_since: DateTime<Utc>,
    promote_at: Instant,
    urgent: bool,
}

#[derive(Debug, Clone)]
struct ActiveWatchSummary {
    expires_at: DateTime<Utc>,
    key: String,
    entry: String,
}

/// Tracks active `log_watch` conditions and emits Tier-2 promotions when they persist or repeat.
#[derive(Debug, Clone)]
pub struct WatchTracker {
    rules: WatchRules,
    next_watch_id: u64,
    pending: BTreeMap<String, PendingWatch>,
    repeat_history: HashMap<String, VecDeque<DateTime<Utc>>>,
    active_summaries: VecDeque<ActiveWatchSummary>,
}

impl Default for WatchTracker {
    fn default() -> Self {
        Self::with_rules(WatchRules::default())
    }
}

impl WatchTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_rules(rules: WatchRules) -> Self {
        Self {
            rules,
            next_watch_id: 1,
            pending: BTreeMap::new(),
            repeat_history: HashMap::new(),
            active_summaries: VecDeque::new(),
        }
    }

    /// Hot-swap watch promotion rules while preserving pending watches and repeat history.
    pub fn apply_rules(&mut self, rules: WatchRules) {
        self.rules = rules;
        while self.active_summaries.len() > self.rules.max_active_context {
            self.active_summaries.pop_front();
        }
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Earliest monotonic deadline among all pending watches (for `tokio::time::sleep_until`).
    #[must_use]
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|w| w.promote_at).min()
    }

    /// Record a Tier-1 `log_watch` verdict for entities present in `shadow`.
    ///
    /// Returns any immediate promotions triggered by hitting `repeat_promote_count` within
    /// `repeat_window_seconds`.
    #[expect(
        clippy::too_many_arguments,
        reason = "structured inputs from a single Tier-1 log_watch verdict"
    )]
    pub fn record_watch(
        &mut self,
        entities_of_interest: &[String],
        event_entities: &[String],
        urgent_entities: &BTreeSet<String>,
        reason: &str,
        note: &str,
        shadow: &ShadowState,
        now_wall: DateTime<Utc>,
        now_mono: Instant,
    ) -> Vec<WatchPromotion> {
        let label = if reason.is_empty() { note } else { reason };
        let targets = select_watch_targets(entities_of_interest, event_entities, shadow);
        let summary_key = if targets.is_empty() {
            label.to_owned()
        } else {
            targets.join(",")
        };
        if !label.is_empty() {
            self.push_active_summary(summary_key, format!("[log_watch] {label}"), now_wall);
        }

        let watch_id = self.next_watch_id;
        self.next_watch_id = self.next_watch_id.saturating_add(1);
        let persist_dur = Duration::from_secs_f64(self.rules.persist_promote_seconds);
        let repeat_window = Duration::from_secs_f64(self.rules.repeat_window_seconds);
        let mut immediate = Vec::new();

        for eid in targets {
            let Some(entity) = shadow.entity(&eid) else {
                continue;
            };
            let observed_state = entity.state.clone();
            let urgent = urgent_entities.contains(&eid);

            let history = self.repeat_history.entry(eid.clone()).or_default();
            while let Some(&oldest) = history.front() {
                if (now_wall - oldest).as_seconds_f64() > repeat_window.as_secs_f64() {
                    history.pop_front();
                } else {
                    break;
                }
            }
            history.push_back(now_wall);

            if history.len() >= self.rules.repeat_promote_count {
                let count = history.len();
                let watched_since = history.front().copied().unwrap_or(now_wall);
                self.repeat_history.remove(&eid);
                self.pending.remove(&eid);
                immediate.push(WatchPromotion {
                    watch_id,
                    entity_id: eid,
                    observed_state,
                    reason: reason.to_owned(),
                    note: note.to_owned(),
                    trigger: PromotionTrigger::Repeated { count },
                    watched_since,
                    urgent,
                });
                continue;
            }

            // Preserve original deadline if the entity is already pending in the same state so
            // repeat watches cannot push the persistence promotion out indefinitely.
            if let Some(existing) = self.pending.get_mut(&eid)
                && existing.observed_state == observed_state
            {
                existing.urgent |= urgent;
                if !reason.is_empty() {
                    reason.clone_into(&mut existing.reason);
                }
                if !note.is_empty() {
                    note.clone_into(&mut existing.note);
                }
                continue;
            }

            self.pending.insert(
                eid,
                PendingWatch {
                    watch_id,
                    observed_state,
                    reason: reason.to_owned(),
                    note: note.to_owned(),
                    watched_since: now_wall,
                    promote_at: now_mono + persist_dur,
                    urgent,
                },
            );
        }

        immediate
    }

    /// Cancel a pending watch if the entity transitioned away from its watched state.
    pub fn on_entity_state_changed(&mut self, entity_id: &str, new_state: &str) {
        if let Some(pending) = self.pending.get(entity_id)
            && pending.observed_state != new_state
        {
            self.pending.remove(entity_id);
        }
    }

    /// Reconcile pending watches against a freshly synced [`ShadowState`] (e.g. after reconnect).
    pub fn reconcile_with_shadow(&mut self, shadow: &ShadowState) {
        self.pending.retain(|eid, watch| {
            shadow
                .entity(eid)
                .is_some_and(|e| e.state == watch.observed_state)
        });
    }

    /// Clear pending watches and repeat history for entities already escalated or cleared by Tier 2.
    pub fn clear_entities(&mut self, entities: &[String]) {
        for eid in entities {
            self.pending.remove(eid);
            self.repeat_history.remove(eid);
        }
    }

    /// Drain all pending watches whose persistence deadline has elapsed.
    ///
    /// Entities that disappeared or changed away from their watched state are silently dropped.
    pub fn drain_due(&mut self, now_mono: Instant, shadow: &ShadowState) -> Vec<WatchPromotion> {
        let due_ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, w)| w.promote_at <= now_mono)
            .map(|(eid, _)| eid.clone())
            .collect();

        let mut promoted = Vec::new();
        for eid in due_ids {
            let Some(watch) = self.pending.remove(&eid) else {
                continue;
            };
            if shadow
                .entity(&eid)
                .is_some_and(|e| e.state == watch.observed_state)
            {
                self.repeat_history.remove(&eid);
                promoted.push(WatchPromotion {
                    watch_id: watch.watch_id,
                    entity_id: eid,
                    observed_state: watch.observed_state,
                    reason: watch.reason,
                    note: watch.note,
                    trigger: PromotionTrigger::Persisted,
                    watched_since: watch.watched_since,
                    urgent: watch.urgent,
                });
            }
        }
        promoted
    }

    /// Re-arm promoted watches after a short backoff when the downstream worker channel is full.
    pub fn requeue_promotions(&mut self, promotions: Vec<WatchPromotion>, retry_at: Instant) {
        for promo in promotions {
            self.pending
                .entry(promo.entity_id)
                .or_insert_with(|| PendingWatch {
                    watch_id: promo.watch_id,
                    observed_state: promo.observed_state,
                    reason: promo.reason,
                    note: promo.note,
                    watched_since: promo.watched_since,
                    promote_at: retry_at,
                    urgent: promo.urgent,
                });
        }
    }

    /// Return non-expired active watch summaries to keep visible in Tier-1 context regardless of
    /// intervening `[ignore]` episodes.
    pub fn active_summaries(&mut self, now_wall: DateTime<Utc>) -> Vec<String> {
        self.active_summaries
            .retain(|item| item.expires_at > now_wall);
        self.active_summaries
            .iter()
            .map(|item| item.entry.clone())
            .collect()
    }

    fn push_active_summary(&mut self, key: String, entry: String, now_wall: DateTime<Utc>) {
        self.active_summaries
            .retain(|item| item.expires_at > now_wall && item.key != key && item.entry != entry);
        let ttl = chrono::Duration::milliseconds(
            #[expect(
                clippy::cast_possible_truncation,
                reason = "validated rule value <= 1e9 seconds fits comfortably in i64 ms"
            )]
            {
                (self.rules.active_context_ttl_seconds * 1_000.0) as i64
            },
        );
        self.active_summaries.push_back(ActiveWatchSummary {
            expires_at: now_wall + ttl,
            key,
            entry,
        });
        while self.active_summaries.len() > self.rules.max_active_context {
            self.active_summaries.pop_front();
        }
    }
}

fn select_watch_targets(
    entities_of_interest: &[String],
    event_entities: &[String],
    shadow: &ShadowState,
) -> Vec<String> {
    let from_eoi: BTreeSet<String> = entities_of_interest
        .iter()
        .filter(|eid| !eid.is_empty() && shadow.entities().contains_key(eid.as_str()))
        .cloned()
        .collect();
    if !from_eoi.is_empty() {
        return from_eoi.into_iter().collect();
    }
    event_entities
        .iter()
        .filter(|eid| !eid.is_empty() && shadow.entities().contains_key(eid.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
