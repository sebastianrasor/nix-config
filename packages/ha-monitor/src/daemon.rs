//! Orchestration loop for the two-tier HA anomaly monitor daemon.
//!
//! Uses a single-owner Tokio state-engine actor for `ShadowState`, `TelemetryFilter`,
//! `EpisodeCoalescer`, `SyntheticWatchdog`, and `BenignClearanceTracker` (no hot-path mutexes
//! and no 500 ms polling loop), fed by bounded channels with explicit backpressure.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::alerts::{
    AlertError, AlertManager, BenignClearanceTracker, DEFAULT_AUDIT_JOURNAL_MAX_BYTES,
    JournalEntry, JournalEventRef, is_never_suppress_domain,
};
use crate::coalescer::EpisodeCoalescer;
use crate::config::{ConfigError, MonitorConfig};
use crate::filter::{SemanticEvent, TelemetryFilter};
use crate::ops::{
    DaemonStatus, LiveAuditContext, StatusRequest, Tier1Counts, query_live_audit_context,
    sd_notify_async, sd_watchdog_interval, serve_status_socket,
};
use crate::rules::{MonitorRules, RulesLoader};
use crate::state::{ShadowState, format_local_time};
use crate::storage::{MonitorStore, StorageError};
use crate::tier1::{Tier1Action, Tier1Error, Tier1Evaluator, Tier1Verdict, Tier1Watcher};
use crate::tier2::{
    Tier2Error, Tier2Investigator, Tier2Runner, Tier2Verdict, archive_and_clean_conversation,
    sync_readonly_mcp_config,
};
use crate::watchdog::SyntheticWatchdog;
use crate::ws_client::run_websocket_loop;
use crate::{Severity, entity_object_id, now_unix_secs, truncate_chars};

const ENGINE_CHANNEL_CAPACITY: usize = 256;
const EPISODE_CHANNEL_CAPACITY: usize = 32;
const MAX_BACKPRESSURE_EVENTS: usize = 200;

/// Errors raised while starting or executing daemon commands.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("HA token file missing: {0}")]
    MissingTokenFile(String),
    #[error("HA token file is empty: {0}")]
    EmptyTokenFile(String),
    #[error("Config error: {0}")]
    Config(#[from] ConfigError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Tier-1 error: {0}")]
    Tier1(#[from] Tier1Error),
    #[error("Tier-2 error: {0}")]
    Tier2(#[from] Tier2Error),
    #[error("Alert error: {0}")]
    Alert(#[from] AlertError),
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
}

/// Flushed episode batch emitted by the state-engine actor to the Tier-1/Tier-2 worker.
#[derive(Debug, Clone)]
pub struct FlushedEpisode {
    pub events: Vec<SemanticEvent>,
    pub context_summary: String,
    pub flush_ts: f64,
}

/// Snapshot of recent context requested by the worker immediately before Tier-1 evaluation.
#[derive(Debug, Clone)]
pub struct Tier1Context {
    pub recent_episodes: Vec<String>,
    pub cleared_notes: Vec<String>,
}

/// Atomic escalation admission result from the state-engine actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EscalationAdmission {
    SuppressedBenign { entities: Vec<String> },
    SuppressedInFlight { entities: Vec<String> },
    Admitted { tracked_entities: Vec<String> },
}

/// Strongly typed Tier-2 verdict outcome recorded in the state-engine actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tier2Outcome {
    Alert {
        severity: Severity,
        title: String,
    },
    Benign {
        event_entities: Vec<String>,
        entities_of_interest: Vec<String>,
        title: String,
        message: String,
        suggested_baseline_note: String,
    },
}

/// Messages processed sequentially by the single-owner [`StateEngine`] actor.
#[derive(Debug)]
pub enum EngineMsg {
    AliasesLoaded(HashMap<String, Vec<String>>),
    WsEvent {
        event: Value,
        is_initial: bool,
    },
    GetTier1Context {
        now: f64,
        reply: oneshot::Sender<Tier1Context>,
    },
    RecordTier1Error,
    RecordIgnore {
        summary: String,
    },
    RecordWatch {
        label: String,
    },
    AdmitEscalation {
        has_urgent: bool,
        event_entities: Vec<String>,
        label: String,
        now: f64,
        reply: oneshot::Sender<EscalationAdmission>,
    },
    RecordTier2Error {
        label: String,
    },
    RecordTier2Verdict {
        outcome: Tier2Outcome,
        now: f64,
        reply: oneshot::Sender<HashSet<String>>,
    },
    Status(StatusRequest),
}

/// Cheaply cloneable handle for communicating with the single-owner [`StateEngine`] actor.
#[derive(Debug, Clone)]
pub struct EngineHandle {
    tx: mpsc::Sender<EngineMsg>,
    release_tx: mpsc::UnboundedSender<Vec<String>>,
}

impl EngineHandle {
    /// Send a WebSocket event to the actor, dropping only if the actor has shut down.
    pub fn try_send_ws_event(&self, event: Value, is_initial: bool) {
        if self
            .tx
            .try_send(EngineMsg::WsEvent { event, is_initial })
            .is_err()
        {
            warn!("State engine queue full or closed; dropping WebSocket event");
        }
    }

    /// Send updated entity registry aliases to the actor.
    pub fn try_send_aliases(&self, aliases: HashMap<String, Vec<String>>) {
        if self.tx.try_send(EngineMsg::AliasesLoaded(aliases)).is_err() {
            warn!("State engine queue full or closed; dropping alias update");
        }
    }

    pub async fn tier1_context(&self, now: f64) -> Option<Tier1Context> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineMsg::GetTier1Context { now, reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn record_tier1_error(&self) {
        let _ = self.tx.send(EngineMsg::RecordTier1Error).await;
    }

    pub async fn record_ignore(&self, summary: String) {
        let _ = self.tx.send(EngineMsg::RecordIgnore { summary }).await;
    }

    pub async fn record_watch(&self, label: String) {
        let _ = self.tx.send(EngineMsg::RecordWatch { label }).await;
    }

    pub async fn admit_escalation(
        &self,
        has_urgent: bool,
        event_entities: Vec<String>,
        label: String,
        now: f64,
    ) -> Option<EscalationAdmission> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineMsg::AdmitEscalation {
                has_urgent,
                event_entities,
                label,
                now,
                reply,
            })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn record_tier2_error(&self, label: String) {
        let _ = self.tx.send(EngineMsg::RecordTier2Error { label }).await;
    }

    pub async fn record_tier2_verdict(&self, outcome: Tier2Outcome, now: f64) -> HashSet<String> {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(EngineMsg::RecordTier2Verdict {
                outcome,
                now,
                reply,
            })
            .await
            .is_err()
        {
            return HashSet::new();
        }
        rx.await.unwrap_or_default()
    }

    pub async fn daemon_status(&self) -> Option<DaemonStatus> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(EngineMsg::Status(StatusRequest::Status(reply)))
            .await
            .ok()?;
        rx.await.ok()
    }

    fn release_guard(&self, tracked: Vec<String>) -> InFlightGuard {
        InFlightGuard {
            release_tx: self.release_tx.clone(),
            tracked,
        }
    }
}

struct InFlightGuard {
    release_tx: mpsc::UnboundedSender<Vec<String>>,
    tracked: Vec<String>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.tracked.is_empty() {
            let entities = std::mem::take(&mut self.tracked);
            let _ = self.release_tx.send(entities);
        }
    }
}

/// Single-owner actor holding all live entity, filter, coalescer, watchdog, and clearance state.
pub struct StateEngine {
    pub shadow: ShadowState,
    pub filter: TelemetryFilter,
    pub coalescer: EpisodeCoalescer,
    pub watchdog: SyntheticWatchdog,
    pub clearances: BenignClearanceTracker,
    pub recent_episodes: VecDeque<String>,
    pub in_flight_entities: HashMap<String, usize>,
    pub tier1_counts: Tier1Counts,
    pub recent_cap: usize,
    rules_loader: Option<RulesLoader>,
    started_at: Instant,
    alerts: Arc<AlertManager>,
    ws_connected_rx: watch::Receiver<bool>,
}

impl std::fmt::Debug for StateEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateEngine")
            .field("entity_count", &self.shadow.entities.len())
            .field("alias_count", &self.shadow.entity_aliases.len())
            .field("queued_events", &self.coalescer.len())
            .field("in_flight_entities", &self.in_flight_entities)
            .field("tier1_counts", &self.tier1_counts)
            .field("recent_cap", &self.recent_cap)
            .field("has_rules_loader", &self.rules_loader.is_some())
            .finish_non_exhaustive()
    }
}

impl StateEngine {
    #[must_use]
    pub fn new(alerts: Arc<AlertManager>, ws_connected_rx: watch::Receiver<bool>) -> Self {
        let recent_cap = 5;
        Self {
            shadow: ShadowState::new(),
            filter: TelemetryFilter::new(),
            coalescer: EpisodeCoalescer::default(),
            watchdog: SyntheticWatchdog::new(),
            clearances: BenignClearanceTracker::default(),
            recent_episodes: VecDeque::with_capacity(recent_cap),
            in_flight_entities: HashMap::new(),
            tier1_counts: Tier1Counts::default(),
            recent_cap,
            rules_loader: None,
            started_at: Instant::now(),
            alerts,
            ws_connected_rx,
        }
    }

    #[must_use]
    pub fn with_shadow(mut self, shadow: ShadowState) -> Self {
        self.shadow = shadow;
        self
    }

    #[must_use]
    pub fn with_filter(mut self, filter: TelemetryFilter) -> Self {
        self.filter = filter;
        self
    }

    #[must_use]
    pub fn with_coalescer(mut self, coalescer: EpisodeCoalescer) -> Self {
        self.coalescer = coalescer;
        self
    }

    #[must_use]
    pub fn with_watchdog(mut self, watchdog: SyntheticWatchdog) -> Self {
        self.watchdog = watchdog;
        self
    }

    #[must_use]
    pub fn with_clearances(mut self, clearances: BenignClearanceTracker) -> Self {
        self.clearances = clearances;
        self
    }

    #[must_use]
    pub fn with_recent_cap(mut self, recent_cap: usize) -> Self {
        self.recent_cap = recent_cap;
        self.recent_episodes.truncate(recent_cap);
        self
    }

    /// Attach a [`RulesLoader`] to hot-reload `monitor-rules.json` on mtime changes.
    #[must_use]
    pub fn with_rules_loader(mut self, loader: RulesLoader) -> Self {
        self.rules_loader = Some(loader);
        self
    }

    /// Apply hot-reloaded [`MonitorRules`] across shadow state, filter, and watchdog.
    pub fn apply_rules(&mut self, rules: MonitorRules) {
        self.shadow.apply_rules(rules.household);
        self.filter.apply_rules(rules.filter);
        self.watchdog.apply_rules(rules.watchdog);
    }
    /// Spawn the actor onto the Tokio runtime and return its handle, flushed-episode receiver,
    /// and join handle.
    #[must_use]
    pub fn spawn(
        mut self,
        watchdog_interval: Duration,
        mut stop_rx: watch::Receiver<bool>,
    ) -> (
        EngineHandle,
        mpsc::Receiver<FlushedEpisode>,
        tokio::task::JoinHandle<Self>,
    ) {
        let (tx, mut rx) = mpsc::channel(ENGINE_CHANNEL_CAPACITY);
        let (release_tx, mut release_rx) = mpsc::unbounded_channel::<Vec<String>>();
        let (episode_tx, episode_rx) = mpsc::channel(EPISODE_CHANNEL_CAPACITY);
        let handle = EngineHandle { tx, release_tx };

        let task = tokio::spawn(async move {
            let mut watchdog_tick =
                tokio::time::interval(watchdog_interval.max(Duration::from_secs(1)));
            watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            watchdog_tick.reset();

            let mut rules_tick = tokio::time::interval(Duration::from_secs(30));
            rules_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            rules_tick.reset();

            let mut sd_watchdog = sd_watchdog_interval().map(|interval| {
                let mut tick = tokio::time::interval(interval);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick
            });

            loop {
                let flush_sleep = async {
                    match self.coalescer.next_deadline() {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let sd_tick = async {
                    match sd_watchdog.as_mut() {
                        Some(tick) => {
                            tick.tick().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };

                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    Some(released) = release_rx.recv() => {
                        self.release_in_flight(&released);
                    }
                    msg = rx.recv() => {
                        let Some(msg) = msg else {
                            break;
                        };
                        self.handle_message(msg).await;
                    }
                    () = flush_sleep => {
                        self.flush_to_worker(&episode_tx);
                    }
                    _ = watchdog_tick.tick() => {
                        let now_wall = now_unix_secs();
                        let now_mono = Instant::now();
                        for ev in self.watchdog.scan(&self.shadow, now_wall) {
                            self.coalescer.add(ev, now_mono);
                        }
                    }
                    _ = rules_tick.tick() => {
                        if let Some(loader) = &mut self.rules_loader
                            && let Some(updated) = loader.reload_if_changed()
                        {
                            info!("Hot-reloaded monitor rules from {}", loader.path().display());
                            self.apply_rules(updated);
                        }
                    }
                    () = sd_tick => {
                        let status_line = self.systemd_status_line();
                        sd_notify_async(&format!("WATCHDOG=1\nSTATUS={status_line}")).await;
                    }
                }
            }
            self
        });

        (handle, episode_rx, task)
    }

    fn push_recent(&mut self, entry: String) {
        if self.recent_cap == 0 {
            return;
        }
        while self.recent_episodes.len() >= self.recent_cap {
            self.recent_episodes.pop_front();
        }
        self.recent_episodes.push_back(entry);
    }

    fn release_in_flight(&mut self, entities: &[String]) {
        for eid in entities {
            if let Some(count) = self.in_flight_entities.get_mut(eid) {
                if *count <= 1 {
                    self.in_flight_entities.remove(eid);
                } else {
                    *count -= 1;
                }
            }
        }
    }

    fn systemd_status_line(&self) -> String {
        let conn = if *self.ws_connected_rx.borrow() {
            "Connected"
        } else {
            "Disconnected"
        };
        let in_flight: usize = self.in_flight_entities.values().sum();
        format!(
            "{conn} ({} entities) | Tier-1: {} ignore / {} watch / {} escalate | Tier-2 in flight: {in_flight}",
            self.shadow.entities.len(),
            self.tier1_counts.ignore,
            self.tier1_counts.log_watch,
            self.tier1_counts.escalate,
        )
    }

    fn flush_to_worker(&mut self, episode_tx: &mpsc::Sender<FlushedEpisode>) {
        let now_mono = Instant::now();
        if !self.coalescer.should_flush(now_mono) {
            return;
        }
        let events = self.coalescer.flush();
        if events.is_empty() {
            return;
        }
        let now_wall = now_unix_secs();
        let context_summary = self.shadow.build_context_summary(now_wall);
        let batch = FlushedEpisode {
            events,
            context_summary,
            flush_ts: now_wall,
        };
        if let Err(err) = episode_tx.try_send(batch) {
            match err {
                mpsc::error::TrySendError::Full(returned) => {
                    warn!(
                        "Episode channel full (Tier-1 backed up); requeuing {} events with cap {MAX_BACKPRESSURE_EVENTS}",
                        returned.events.len()
                    );
                    self.coalescer.requeue_bounded(
                        returned.events,
                        now_mono,
                        MAX_BACKPRESSURE_EVENTS,
                    );
                }
                mpsc::error::TrySendError::Closed(_) => {}
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "central single-owner actor message dispatch"
    )]
    async fn handle_message(&mut self, msg: EngineMsg) {
        match msg {
            EngineMsg::AliasesLoaded(aliases) => {
                let count = aliases.len();
                self.shadow.set_aliases(aliases);
                info!("Loaded entity registry aliases for {count} entities");
            }
            EngineMsg::WsEvent { event, is_initial } => {
                self.handle_ws_event(&event, is_initial).await;
            }
            EngineMsg::GetTier1Context { now, reply } => {
                let ctx = Tier1Context {
                    recent_episodes: self.recent_episodes.iter().cloned().collect(),
                    cleared_notes: self.clearances.active_notes(now),
                };
                let _ = reply.send(ctx);
            }
            EngineMsg::RecordTier1Error => {
                self.tier1_counts.errors += 1;
            }
            EngineMsg::RecordIgnore { summary } => {
                self.tier1_counts.ignore += 1;
                self.push_recent(summary);
            }
            EngineMsg::RecordWatch { label } => {
                self.tier1_counts.log_watch += 1;
                self.push_recent(format!("[log_watch] {label}"));
            }
            EngineMsg::AdmitEscalation {
                has_urgent,
                event_entities,
                label,
                now,
                reply,
            } => {
                let decision = self.admit_escalation(has_urgent, event_entities, &label, now);
                let _ = reply.send(decision);
            }
            EngineMsg::RecordTier2Error { label } => {
                self.push_recent(format!("[tier2_error] {label}"));
            }
            EngineMsg::RecordTier2Verdict {
                outcome,
                now,
                reply,
            } => {
                let valid: HashSet<String> = self.shadow.entities.keys().cloned().collect();
                match outcome {
                    Tier2Outcome::Alert { severity, title } => {
                        self.push_recent(format!("[alert:{severity}] {title}"));
                    }
                    Tier2Outcome::Benign {
                        event_entities,
                        entities_of_interest,
                        title,
                        message,
                        suggested_baseline_note,
                    } => {
                        let mut cleared: HashSet<String> = event_entities.into_iter().collect();
                        for eid in entities_of_interest {
                            if valid.contains(&eid) {
                                cleared.insert(eid);
                            }
                        }
                        let clearance_note = if !suggested_baseline_note.is_empty() {
                            suggested_baseline_note
                        } else if !title.is_empty() {
                            title.clone()
                        } else {
                            truncate_chars(&message, 160).to_owned()
                        };
                        self.clearances.record(cleared, &clearance_note, now);
                        let label = if title.is_empty() {
                            clearance_note
                        } else {
                            title
                        };
                        self.push_recent(format!("[cleared_benign] {label}"));
                    }
                }
                let _ = reply.send(valid);
            }
            EngineMsg::Status(req) => {
                let now = now_unix_secs();
                match req {
                    StatusRequest::Status(reply) => {
                        let status = DaemonStatus {
                            uptime_seconds: self.started_at.elapsed().as_secs(),
                            ws_connected: *self.ws_connected_rx.borrow(),
                            entity_count: self.shadow.entities.len(),
                            alias_count: self.shadow.entity_aliases.len(),
                            in_flight_tier2: self.in_flight_entities.values().sum(),
                            queued_episode_events: self.coalescer.len(),
                            tier1_counts: self.tier1_counts.clone(),
                            active_alerts: self.alerts.active_fingerprints(now),
                            active_clearances: self.clearances.active_notes(now),
                            watchdog_active_cooldowns: self.watchdog.active_cooldown_count(),
                        };
                        let _ = reply.send(status);
                    }
                    StatusRequest::AuditContext(reply) => {
                        let ctx = LiveAuditContext {
                            ws_connected: *self.ws_connected_rx.borrow(),
                            entity_count: self.shadow.entities.len(),
                            context_summary: self.shadow.build_context_summary(now),
                            active_clearances: self.clearances.active_notes(now),
                        };
                        let _ = reply.send(ctx);
                    }
                }
            }
        }
    }

    async fn handle_ws_event(&mut self, event: &Value, is_initial: bool) {
        let now_wall = now_unix_secs();
        let now_mono = Instant::now();
        if is_initial {
            self.shadow.reset();
        }
        let changes = self.shadow.apply_event(event, Some(now_wall));
        let ctx = self.shadow.household_context();
        if is_initial {
            for ch in &changes {
                if let Some(entity) = self.shadow.entities.get(&ch.entity_id) {
                    let _ = self
                        .filter
                        .process(ch, entity, &ctx, |id| self.shadow.entities.contains_key(id));
                }
            }
            let entity_count = self.shadow.entities.len();
            info!("Initial entity sync complete ({entity_count} entities)");
            let status_line = self.systemd_status_line();
            sd_notify_async(&format!("STATUS={status_line}")).await;
            return;
        }

        let mut feedback_fps = Vec::new();
        for ch in &changes {
            if ch.entity_id == self.shadow.rules.feedback_entity
                && !ch.new_state.is_empty()
                && ch.old_state.as_deref() != Some(ch.new_state.as_str())
                && !matches!(ch.new_state.as_str(), "unknown" | "unavailable")
            {
                let fp = ch
                    .new_state
                    .split_once('|')
                    .map_or(ch.new_state.as_str(), |(p, _)| p)
                    .trim();
                if !fp.is_empty() {
                    feedback_fps.push(fp.to_owned());
                }
                continue;
            }
            if let Some(entity) = self.shadow.entities.get(&ch.entity_id)
                && let Some(semantic) = self
                    .filter
                    .process(ch, entity, &ctx, |id| self.shadow.entities.contains_key(id))
            {
                self.coalescer.add(semantic, now_mono);
            }
        }

        if !feedback_fps.is_empty() {
            let alerts = Arc::clone(&self.alerts);
            tokio::spawn(async move {
                for fp in feedback_fps {
                    if let Some(learned) = alerts.apply_learned_baseline(&fp) {
                        info!("Learned baseline pattern for fingerprint={fp} from feedback");
                        alerts.append_journal_entry(&JournalEntry::BaselineLearned {
                            ts: now_wall,
                            fingerprint: &fp,
                            note: &learned,
                        });
                    }
                }
            });
        }
    }

    fn admit_escalation(
        &mut self,
        has_urgent: bool,
        event_entities: Vec<String>,
        label: &str,
        now: f64,
    ) -> EscalationAdmission {
        if self
            .clearances
            .is_suppressed_entities(has_urgent, &event_entities, now)
        {
            self.tier1_counts.suppressed_benign += 1;
            self.push_recent(format!("[suppressed_benign] {label}"));
            return EscalationAdmission::SuppressedBenign {
                entities: event_entities,
            };
        }

        let can_dedup = !has_urgent
            && !event_entities.is_empty()
            && !event_entities
                .iter()
                .any(|eid| is_never_suppress_domain(eid));

        if can_dedup
            && event_entities
                .iter()
                .all(|eid| self.in_flight_entities.get(eid).copied().unwrap_or(0) > 0)
        {
            self.tier1_counts.suppressed_inflight += 1;
            self.push_recent(format!("[suppressed_inflight] {label}"));
            return EscalationAdmission::SuppressedInFlight {
                entities: event_entities,
            };
        }

        self.tier1_counts.escalate += 1;
        for eid in &event_entities {
            *self.in_flight_entities.entry(eid.clone()).or_insert(0) += 1;
        }
        EscalationAdmission::Admitted {
            tracked_entities: event_entities,
        }
    }
}

fn build_components(
    config: &MonitorConfig,
) -> Result<(Tier1Watcher, Tier2Investigator, AlertManager), DaemonError> {
    let store = MonitorStore::open_with_legacy_migration(
        config.db_file(),
        Some(&config.state_file()),
        Some(&config.journal_file()),
    )?;
    let tier1 = Tier1Watcher::new(
        &config.llama_url,
        config.baseline_file(),
        config.tier1_timeout,
    )?;
    let tier2 = Tier2Investigator::from_config(config);
    let alerts = AlertManager::new(
        store,
        config.suggested_notes_file(),
        config.notify_webhook_url_file.clone(),
        Some(config.baseline_file()),
        config.alert_cooldown,
        config.journal_max_rows,
    );
    Ok((tier1, tier2, alerts))
}

fn unique_sorted_entities(events: &[SemanticEvent]) -> Vec<String> {
    events
        .iter()
        .filter(|ev| !ev.entity_id.is_empty())
        .map(|ev| ev.entity_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

async fn archive_benign_transcript(
    config: &MonitorConfig,
    verdict: &Tier2Verdict,
) -> Option<String> {
    if verdict.alert || verdict.conversation_id.is_empty() {
        return None;
    }
    archive_and_clean_conversation(
        &config.agy_bin,
        &verdict.conversation_id,
        &verdict.fingerprint,
        &config.transcripts_dir(),
        None,
        config.max_saved_transcripts,
        None,
    )
    .await
    .map(|p| p.to_string_lossy().into_owned())
}

fn read_trimmed_or_empty(path: &Path) -> Result<String, std::io::Error> {
    if path.is_file() {
        Ok(fs::read_to_string(path)?.trim().to_owned())
    } else {
        Ok(String::new())
    }
}

#[must_use]
pub fn format_episode_summary(events: &[SemanticEvent], now: f64, max_items: usize) -> String {
    let ts = format_local_time(events.last().map_or(now, |e| e.timestamp), "%H:%M");
    let parts: Vec<String> = events
        .iter()
        .take(max_items)
        .map(|ev| format!("{} ({})", entity_object_id(&ev.entity_id), ev.detail))
        .collect();
    let suffix = if events.len() > max_items {
        format!(" (+{} more)", events.len() - max_items)
    } else {
        String::new()
    };
    format!("{ts} {}{suffix}", parts.join(", "))
}

/// Process a single flushed episode: run Tier-1 triage, consult the state actor for suppression
/// and in-flight dedup, and spawn Tier-2 escalations without blocking subsequent episodes.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "explicit dependency injection for testable episode orchestration"
)]
pub async fn process_episode<T1, T2>(
    config: &MonitorConfig,
    events: Vec<SemanticEvent>,
    context_summary: String,
    engine: &EngineHandle,
    tier1: &T1,
    tier2: &Arc<T2>,
    alerts: &Arc<AlertManager>,
    now: f64,
    tier2_semaphore: Option<&Arc<Semaphore>>,
    tier2_tasks: Option<&mut JoinSet<()>>,
) where
    T1: Tier1Evaluator,
    T2: Tier2Runner + 'static,
{
    if events.is_empty() {
        return;
    }
    let active = alerts.active_fingerprints(now);
    let Some(t1_ctx) = engine.tier1_context(now).await else {
        return;
    };

    let t1 = match tier1
        .evaluate(
            &events,
            &context_summary,
            &t1_ctx.recent_episodes,
            &active,
            &t1_ctx.cleared_notes,
        )
        .await
    {
        Ok(verdict) => verdict,
        Err(err) => {
            warn!("Tier-1 evaluation failed ({} events): {err}", events.len());
            engine.record_tier1_error().await;
            let err_str = err.to_string();
            alerts.append_journal_entry(&JournalEntry::Tier1Error {
                ts: now,
                event_count: events.len(),
                error: &err_str,
            });
            return;
        }
    };

    info!(
        "Tier-1 verdict: action={} events={} reason={}",
        t1.action.as_str(),
        events.len(),
        t1.reason
    );

    if t1.action == Tier1Action::Ignore {
        let summary = format!("[ignore] {}", format_episode_summary(&events, now, 4));
        engine.record_ignore(summary).await;
        return;
    }

    if t1.action == Tier1Action::LogWatch {
        engine.record_watch(t1.label().to_owned()).await;
        let event_refs: Vec<JournalEventRef<'_>> = events
            .iter()
            .map(|e| JournalEventRef {
                entity_id: &e.entity_id,
                kind: e.kind.as_str(),
                detail: &e.detail,
            })
            .collect();
        alerts.append_journal_entry(&JournalEntry::Tier1Watch {
            ts: now,
            reason: &t1.reason,
            note: &t1.note,
            entities: &t1.entities_of_interest,
            events: event_refs,
        });
        return;
    }

    let has_urgent = events.iter().any(|ev| ev.urgent);
    let event_entities = unique_sorted_entities(&events);
    let Some(admission) = engine
        .admit_escalation(has_urgent, event_entities, t1.label().to_owned(), now)
        .await
    else {
        return;
    };

    let tracked_entities = match admission {
        EscalationAdmission::SuppressedBenign { entities } => {
            info!(
                "Suppressing repeat Tier-1 escalation covered by recent Tier-2 benign clearance (entities={})",
                entities.join(",")
            );
            alerts.append_journal_entry(&JournalEntry::Tier1Suppressed {
                ts: now,
                reason: &t1.reason,
                entities: &entities,
                in_flight: false,
            });
            return;
        }
        EscalationAdmission::SuppressedInFlight { entities } => {
            info!(
                "Suppressing duplicate Tier-1 escalation while Tier-2 investigation is already in flight (entities={})",
                entities.join(",")
            );
            alerts.append_journal_entry(&JournalEntry::Tier1Suppressed {
                ts: now,
                reason: &t1.reason,
                entities: &entities,
                in_flight: true,
            });
            return;
        }
        EscalationAdmission::Admitted { tracked_entities } => tracked_entities,
    };

    let guard = engine.release_guard(tracked_entities);
    let fut = run_tier2_escalation(
        config.clone(),
        events,
        context_summary,
        t1,
        t1_ctx.recent_episodes,
        engine.clone(),
        Arc::clone(tier2),
        Arc::clone(alerts),
        now,
        tier2_semaphore.map(Arc::clone),
        guard,
    );
    if let Some(tasks) = tier2_tasks {
        tasks.spawn(fut);
    } else {
        fut.await;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "owned task state moved into spawned Tier-2 future"
)]
async fn run_tier2_escalation<T2: Tier2Runner + 'static>(
    config: MonitorConfig,
    events: Vec<SemanticEvent>,
    context_summary: String,
    t1: Tier1Verdict,
    recent_list: Vec<String>,
    engine: EngineHandle,
    tier2: Arc<T2>,
    alerts: Arc<AlertManager>,
    now: f64,
    tier2_semaphore: Option<Arc<Semaphore>>,
    in_flight_guard: InFlightGuard,
) {
    let _guard = in_flight_guard;
    let permit = if let Some(sem) = &tier2_semaphore {
        sem.acquire().await.ok()
    } else {
        None
    };

    let t2_result = tier2
        .investigate_escalation(&events, &context_summary, &t1, &recent_list)
        .await;
    drop(permit);

    let t2 = match t2_result {
        Ok(verdict) => verdict,
        Err(err) => {
            error!("Tier-2 investigation failed: {err}");
            engine.record_tier2_error(t1.label().to_owned()).await;
            let err_str = err.to_string();
            alerts.append_journal_entry(&JournalEntry::Tier2Error {
                ts: now,
                tier1_reason: &t1.reason,
                error: &err_str,
            });
            return;
        }
    };

    let outcome = if t2.alert {
        Tier2Outcome::Alert {
            severity: t2.severity,
            title: t2.title.clone(),
        }
    } else {
        Tier2Outcome::Benign {
            event_entities: events.into_iter().map(|e| e.entity_id).collect(),
            entities_of_interest: t1.entities_of_interest.clone(),
            title: t2.title.clone(),
            message: t2.message.clone(),
            suggested_baseline_note: t2.suggested_baseline_note.clone(),
        }
    };
    let valid_entities = engine.record_tier2_verdict(outcome, now_unix_secs()).await;

    let notified = match alerts.dispatch(&t2, now, Some(&valid_entities)).await {
        Ok(sent) => sent,
        Err(err) => {
            error!("Alert webhook dispatch failed: {err}");
            false
        }
    };
    let saved_transcript = archive_benign_transcript(&config, &t2).await;

    info!(
        "Tier-2 verdict: alert={} severity={} fingerprint={} notified={} actions={}",
        t2.alert,
        t2.severity,
        t2.fingerprint,
        notified,
        t2.proposed_actions.len()
    );
    alerts.append_journal_entry(&JournalEntry::Tier2Escalation {
        ts: now,
        tier1_reason: &t1.reason,
        alert: t2.alert,
        severity: t2.severity,
        fingerprint: &t2.fingerprint,
        title: &t2.title,
        message: &t2.message,
        evidence: &t2.evidence,
        proposed_actions: &t2.proposed_actions,
        conversation_id: &t2.conversation_id,
        saved_transcript: saved_transcript.as_deref(),
        notified,
        suggested_baseline_note: &t2.suggested_baseline_note,
    });
}

/// Run the live Home Assistant WebSocket monitoring daemon until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`DaemonError`] if configuration, token file loading, or HTTP client setup fails.
#[expect(
    clippy::too_many_lines,
    reason = "top-level daemon wiring of actor, WS, worker, and status tasks"
)]
pub async fn run_daemon(config: &MonitorConfig) -> Result<(), DaemonError> {
    if !config.ha_token_file.is_file() {
        return Err(DaemonError::MissingTokenFile(
            config.ha_token_file.to_string_lossy().into_owned(),
        ));
    }
    let token = fs::read_to_string(&config.ha_token_file)?.trim().to_owned();
    if token.is_empty() {
        return Err(DaemonError::EmptyTokenFile(
            config.ha_token_file.to_string_lossy().into_owned(),
        ));
    }

    match sync_readonly_mcp_config(
        &config.global_mcp_config_file,
        &config.workspace_mcp_config_file(),
    ) {
        Ok(true) => info!(
            "Synced read-only MCP config to {}",
            config.workspace_mcp_config_file().display()
        ),
        Ok(false) => warn!(
            "Global MCP config at {} did not contain ha-mcp; leaving workspace MCP config unchanged",
            config.global_mcp_config_file.display()
        ),
        Err(err) => warn!("Failed to sync read-only MCP config: {err}"),
    }

    let ws_url = config.ha_websocket_url()?;
    let (tier1, tier2_raw, alerts_raw) = build_components(config)?;
    let tier2 = Arc::new(tier2_raw);
    let alerts = Arc::new(alerts_raw);
    let clearances = BenignClearanceTracker::new(
        config.tier2_benign_cooldown.as_secs_f64(),
        config.tier2_clearance_ttl.as_secs_f64(),
        6,
    )
    .with_store(alerts.store().clone(), now_unix_secs());
    let mut rules_loader = RulesLoader::new(config.rules_file());
    let initial_rules = rules_loader.load_initial();
    let watchdog =
        SyntheticWatchdog::with_rules(initial_rules.watchdog).with_store(alerts.store().clone());
    let coalescer = EpisodeCoalescer::new(
        config.episode_quiet,
        config.episode_max,
        config.urgent_flush,
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let (ws_connected_tx, ws_connected_rx) = watch::channel(false);

    // Signal listener task for graceful SIGINT / SIGTERM shutdown.
    let sig_stop_tx = stop_tx.clone();
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        let _ = sig_stop_tx.send(true);
    });

    let engine = StateEngine::new(Arc::clone(&alerts), ws_connected_rx)
        .with_shadow(ShadowState::with_rules(initial_rules.household))
        .with_filter(TelemetryFilter::with_rules(initial_rules.filter))
        .with_coalescer(coalescer)
        .with_watchdog(watchdog)
        .with_clearances(clearances)
        .with_recent_cap(5)
        .with_rules_loader(rules_loader);
    let (engine_handle, mut episode_rx, engine_task) =
        engine.spawn(config.watchdog_interval, stop_rx.clone());

    // Local Unix status socket task.
    let (status_req_tx, mut status_req_rx) = mpsc::channel::<StatusRequest>(16);
    let status_forward_engine = engine_handle.clone();
    let status_forward_task = tokio::spawn(async move {
        while let Some(req) = status_req_rx.recv().await {
            if status_forward_engine
                .tx
                .send(EngineMsg::Status(req))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let status_socket_path = config.status_socket_file();
    let status_stop_rx = stop_rx.clone();
    let status_task = tokio::spawn(async move {
        serve_status_socket(&status_socket_path, status_req_tx, status_stop_rx).await;
    });

    // Notify systemd readiness now that SQLite, actor, and status socket are initialized.
    sd_notify_async("READY=1\nSTATUS=Connecting to Home Assistant...").await;

    // WebSocket loop task.
    let ws_engine = engine_handle.clone();
    let mut ws_stop_rx = stop_rx.clone();
    let ws_task = tokio::spawn(async move {
        let alias_engine = ws_engine.clone();
        let on_aliases = move |aliases: HashMap<String, Vec<String>>| {
            alias_engine.try_send_aliases(aliases);
        };
        let on_event = move |event: Value, is_initial: bool| {
            ws_engine.try_send_ws_event(event, is_initial);
        };
        run_websocket_loop(
            &ws_url,
            &token,
            on_event,
            &mut ws_stop_rx,
            Some(on_aliases),
            Some(&ws_connected_tx),
            Duration::from_secs(2),
            Duration::from_secs(60),
        )
        .await;
    });

    // Worker task draining flushed episodes serially through Tier-1 and spawning bounded Tier-2.
    let worker_config = config.clone();
    let worker_engine = engine_handle;
    let worker_tier2 = Arc::clone(&tier2);
    let worker_alerts = Arc::clone(&alerts);
    let mut worker_stop_rx = stop_rx;
    let worker_task = tokio::spawn(async move {
        let sem = Arc::new(Semaphore::new(2));
        let mut tier2_tasks = JoinSet::new();
        loop {
            while let Some(res) = tier2_tasks.try_join_next() {
                if let Err(err) = res {
                    error!("Tier-2 task failed: {err}");
                }
            }
            let item = if *worker_stop_rx.borrow() {
                episode_rx.try_recv().ok()
            } else {
                tokio::select! {
                    _ = worker_stop_rx.changed() => continue,
                    received = episode_rx.recv() => received,
                }
            };
            let Some(batch) = item else {
                break;
            };
            process_episode(
                &worker_config,
                batch.events,
                batch.context_summary,
                &worker_engine,
                &tier1,
                &worker_tier2,
                &worker_alerts,
                batch.flush_ts,
                Some(&sem),
                Some(&mut tier2_tasks),
            )
            .await;
        }
        tier2_tasks.abort_all();
        while tier2_tasks.join_next().await.is_some() {}
    });

    let _ = tokio::join!(
        ws_task,
        engine_task,
        worker_task,
        status_task,
        status_forward_task
    );
    sd_notify_async("STOPPING=1").await;
    Ok(())
}

/// Execute a scheduled deep audit using an injectable [`Tier2Runner`].
///
/// # Errors
///
/// Returns [`DaemonError`] if the audit or webhook dispatch fails.
pub async fn run_audit_with<T2: Tier2Runner>(
    config: &MonitorConfig,
    tier2: &T2,
    alerts: &AlertManager,
    live_context: Option<&LiveAuditContext>,
) -> Result<i32, DaemonError> {
    let now = now_unix_secs();
    let journal_excerpt = alerts.read_audit_journal_summary(100, DEFAULT_AUDIT_JOURNAL_MAX_BYTES);
    let active = alerts.active_fingerprints(now);
    let verdict = tier2
        .run_deep_audit(&journal_excerpt, &active, live_context)
        .await?;
    let notified = alerts.dispatch(&verdict, now, None).await?;
    let saved_transcript = archive_benign_transcript(config, &verdict).await;
    alerts.append_journal_entry(&JournalEntry::DeepAudit {
        ts: now,
        alert: verdict.alert,
        severity: verdict.severity,
        fingerprint: &verdict.fingerprint,
        title: &verdict.title,
        message: &verdict.message,
        evidence: &verdict.evidence,
        conversation_id: &verdict.conversation_id,
        saved_transcript: saved_transcript.as_deref(),
        notified,
        suggested_baseline_note: &verdict.suggested_baseline_note,
    });
    info!(
        "Deep audit complete: alert={} severity={} fingerprint={} notified={notified}",
        verdict.alert, verdict.severity, verdict.fingerprint
    );
    Ok(0)
}

/// Execute a scheduled deep audit, opportunistically querying the live daemon for current context.
///
/// # Errors
///
/// Returns [`DaemonError`] if building components, auditing, or dispatching fails.
pub async fn run_audit(config: &MonitorConfig) -> Result<i32, DaemonError> {
    let _ = sync_readonly_mcp_config(
        &config.global_mcp_config_file,
        &config.workspace_mcp_config_file(),
    );
    let (_, tier2, alerts) = build_components(config)?;
    let live_ctx = query_live_audit_context(&config.status_socket_file()).await;
    run_audit_with(config, &tier2, &alerts, live_ctx.as_ref()).await
}

/// Execute baseline notes review using `agy` and send an informational nudge.
///
/// # Errors
///
/// Returns [`DaemonError`] if reading files, invoking `agy`, or posting the nudge fails.
pub async fn run_baseline_review(config: &MonitorConfig, force: bool) -> Result<i32, DaemonError> {
    let (_, tier2, alerts) = build_components(config)?;
    let suggested_notes = alerts.read_suggested_notes();
    if suggested_notes.is_empty() {
        info!("No suggested baseline notes to review");
        return Ok(0);
    }

    let digest = format!(
        "{:x}",
        Sha256::digest(suggested_notes.join("\n").as_bytes())
    );
    if !force && digest == alerts.last_reviewed_notes_hash() {
        info!("Suggested baseline notes unchanged since last review; skipping");
        return Ok(0);
    }

    let curator_path = config.curator_conversation_id_file();
    let curator_id = read_trimmed_or_empty(&curator_path)?;
    let baseline_text = read_trimmed_or_empty(&config.baseline_file())?;
    let (conv_id, _) = tier2
        .run_baseline_review(
            &baseline_text,
            &suggested_notes,
            (!curator_id.is_empty()).then_some(curator_id.as_str()),
            &config.curator_model,
        )
        .await?;
    if !conv_id.is_empty() && conv_id != curator_id {
        if let Some(parent) = curator_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&curator_path, format!("{conv_id}\n"))?;
    }

    alerts.record_reviewed_notes_hash(&digest);
    let count = suggested_notes.len();
    let noun = if count == 1 { "note" } else { "notes" };
    let notified = alerts
        .send_info_nudge(
            "baseline_review",
            &format!("Baseline Review Ready ({count} {noun})"),
            &format!(
                "Curated {count} new suggested baseline {noun} in Antigravity conversation \
                 'HA Baseline Curator'. Open Antigravity to approve or discard."
            ),
        )
        .await?;
    alerts.append_journal_entry(&JournalEntry::BaselineReview {
        ts: now_unix_secs(),
        note_count: count,
        conversation_id: &conv_id,
        notified,
    });
    info!("Baseline review posted to conversation={conv_id} ({count} {noun}, notified={notified})");
    Ok(0)
}
