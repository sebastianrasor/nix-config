//! Benign Tier-2 clearance tracking to suppress repeat escalation storms.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tracing::warn;

use crate::entity_domain;
use crate::filter::SemanticEvent;
use crate::normalize_whitespace;
use crate::storage::{BenignClearanceSnapshot, MonitorStore};

pub const NEVER_SUPPRESS_DOMAINS: &[&str] = &["lock", "cover", "alarm_control_panel", "alert"];

pub(crate) fn is_never_suppress_domain(entity_id: &str) -> bool {
    NEVER_SUPPRESS_DOMAINS.contains(&entity_domain(entity_id))
}

/// Tracks recent Tier-2 benign clearances to feed Tier-1 and stop repeat escalation storms.
#[derive(Debug, Clone)]
pub struct BenignClearanceTracker {
    cooldown: Duration,
    context_ttl: Duration,
    max_notes: usize,
    entity_cooldowns: HashMap<String, DateTime<Utc>>,
    notes: Vec<(DateTime<Utc>, BTreeSet<String>, String)>,
    store: Option<MonitorStore>,
}

impl Default for BenignClearanceTracker {
    fn default() -> Self {
        Self::new(Duration::from_hours(2), Duration::from_hours(6), 6)
    }
}

impl BenignClearanceTracker {
    #[must_use]
    pub fn new(cooldown: Duration, context_ttl: Duration, max_notes: usize) -> Self {
        Self {
            cooldown,
            context_ttl,
            max_notes,
            entity_cooldowns: HashMap::new(),
            notes: Vec::new(),
            store: None,
        }
    }

    /// Attach a SQLite store, loading non-expired clearances from disk so state survives restarts.
    #[must_use]
    pub fn with_store(mut self, store: MonitorStore, now: DateTime<Utc>) -> Self {
        match store.load_benign_clearances(now) {
            Ok(snapshot) => {
                self.entity_cooldowns = snapshot.entity_cooldowns;
                self.notes = snapshot.notes;
                if self.notes.len() > self.max_notes {
                    let drop_count = self.notes.len() - self.max_notes;
                    self.notes.drain(0..drop_count);
                }
            }
            Err(err) => warn!(error = %err, "Failed to load persisted benign clearances"),
        }
        self.store = Some(store);
        self
    }

    #[must_use]
    pub fn snapshot(&self) -> BenignClearanceSnapshot {
        BenignClearanceSnapshot {
            entity_cooldowns: self.entity_cooldowns.clone(),
            notes: self.notes.clone(),
        }
    }

    /// Return `true` if a SQLite store is attached for persistence.
    #[must_use]
    pub const fn has_store(&self) -> bool {
        self.store.is_some()
    }

    /// Detach the SQLite store handle so callers can persist snapshots off the async runtime.
    pub fn detach_store(&mut self) {
        self.store = None;
    }

    fn persist(&self) {
        if let Some(store) = &self.store
            && let Err(err) = store.save_benign_clearances(&self.snapshot())
        {
            warn!(error = %err, "Failed to persist benign clearances");
        }
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        self.entity_cooldowns.retain(|_, exp| *exp > now);
        self.notes.retain(|(exp, _, _)| *exp > now);
    }

    pub fn record<I, S>(&mut self, entities: I, note: &str, now: DateTime<Utc>)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.prune(now);
        let cooldown_exp = now + self.cooldown;
        let note_exp = now + self.context_ttl;
        let mut recorded_entities = BTreeSet::new();
        let mut saw_never_suppress = false;
        for eid in entities {
            let clean_eid = eid.as_ref().trim();
            if !clean_eid.contains('.') {
                continue;
            }
            if is_never_suppress_domain(clean_eid) {
                saw_never_suppress = true;
                continue;
            }
            self.entity_cooldowns
                .insert(clean_eid.to_owned(), cooldown_exp);
            recorded_entities.insert(clean_eid.to_owned());
        }

        let cleaned_note = normalize_whitespace(note);
        let skip_note =
            cleaned_note.is_empty() || (saw_never_suppress && recorded_entities.is_empty());
        if !skip_note {
            self.notes.retain(|(_, ents, existing)| {
                existing != &cleaned_note
                    && (recorded_entities.is_empty() || ents != &recorded_entities)
            });
            self.notes.push((note_exp, recorded_entities, cleaned_note));
            if self.notes.len() > self.max_notes {
                let drop_count = self.notes.len() - self.max_notes;
                self.notes.drain(0..drop_count);
            }
        }
        self.persist();
    }

    pub fn is_suppressed(&mut self, events: &[SemanticEvent], now: DateTime<Utc>) -> bool {
        let has_urgent = events.iter().any(|ev| ev.urgent);
        let entities: Vec<&str> = events
            .iter()
            .filter(|ev| !ev.entity_id.is_empty())
            .map(|ev| ev.entity_id.as_str())
            .collect();
        self.is_suppressed_entities(has_urgent, &entities, now)
    }

    /// Check suppression directly from unique entity IDs and urgency flag without cloning events.
    pub fn is_suppressed_entities<S: AsRef<str>>(
        &mut self,
        has_urgent: bool,
        entities: &[S],
        now: DateTime<Utc>,
    ) -> bool {
        self.prune(now);
        if entities.is_empty() || has_urgent {
            return false;
        }
        entities.iter().all(|eid| {
            let eid = eid.as_ref();
            !eid.is_empty()
                && !is_never_suppress_domain(eid)
                && self.entity_cooldowns.contains_key(eid)
        })
    }

    pub fn active_notes(&mut self, now: DateTime<Utc>) -> Vec<String> {
        self.prune(now);
        self.notes.iter().map(|(_, _, note)| note.clone()).collect()
    }
}
