//! Orchestration loop for the two-tier HA anomaly monitor daemon.
//!
//! Uses a single-owner Tokio state-engine actor for `ShadowState`, `TelemetryFilter`,
//! `EpisodeCoalescer`, `SyntheticWatchdog`, and `BenignClearanceTracker` (no hot-path mutexes
//! and no 500 ms polling loop), fed by bounded channels with explicit backpressure.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::alerts::{AlertError, AlertManager, LearnButton};
use crate::clearance::{BenignClearanceTracker, is_never_suppress_domain};
use crate::coalescer::EpisodeCoalescer;
use crate::config::{ConfigError, MonitorConfig};
use crate::filter::{EventKind, SemanticEvent, TelemetryFilter};
use crate::journal::{
    DEFAULT_AUDIT_JOURNAL_MAX_BYTES, JournalEntry, JournalEventRef, VerdictJournal,
};
use crate::ops::{
    DaemonStatus, LiveAuditContext, StatusRequest, Tier1Counts, query_live_audit_context,
    sd_notify_async, sd_watchdog_interval, serve_status_socket,
};
use crate::rules::{MonitorRules, RulesLoader};
use crate::state::{EntitiesEvent, ShadowState};
use crate::storage::{MonitorStore, StorageError};
use crate::tier1::{Tier1Action, Tier1Error, Tier1Evaluator, Tier1Verdict, Tier1Watcher};
use crate::tier2::{
    ProcessRunner, Tier2Error, Tier2Investigator, Tier2Runner, Tier2Verdict,
    archive_and_clean_conversation, is_valid_conversation_id, sync_readonly_mcp_config,
};
use crate::watch_tracker::{PromotionTrigger, WatchPromotion, WatchTracker};
use crate::watchdog::SyntheticWatchdog;
use crate::ws_client::{SyncPhase, WsLoopConfig, run_websocket_loop};
use crate::{
    Severity, build_http_client, entity_object_id, format_local_time, truncate_chars, write_atomic,
};

const ENGINE_CHANNEL_CAPACITY: usize = 256;
const EPISODE_CHANNEL_CAPACITY: usize = 32;
const MAX_BACKPRESSURE_EVENTS: usize = 200;
const RULES_RELOAD_INTERVAL: Duration = Duration::from_secs(30);
const WATCH_RETRY_BACKOFF: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_TIER2: usize = 2;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Clock source used when recording Tier-2 completion timestamps (cooldowns, journal, action TTL).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompletionClock {
    /// Use wall-clock `Utc::now()` when Tier-2 finishes.
    #[default]
    Wall,
    /// Reuse the episode's `flush_ts` for deterministic testing.
    FlushTimestamp,
}

/// Errors raised while starting or executing daemon commands.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("HA token file missing: {}", .0.display())]
    MissingTokenFile(PathBuf),
    #[error("HA token file is empty: {}", .0.display())]
    EmptyTokenFile(PathBuf),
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
    #[error("Background daemon task failed: {0}")]
    TaskFailed(String),
}

/// Flushed episode batch emitted by the state-engine actor to the Tier-1/Tier-2 worker.
#[derive(Debug, Clone)]
pub struct FlushedEpisode {
    pub events: Vec<SemanticEvent>,
    pub context_summary: String,
    pub flush_ts: DateTime<Utc>,
}

/// Work item emitted by [`StateEngine`] to the Tier-1/Tier-2 worker.
#[derive(Debug, Clone)]
pub enum WorkerItem {
    /// New coalesced episode awaiting Tier-1 triage.
    Episode(FlushedEpisode),
    /// Previously `log_watch`ed anomaly promoted directly to Tier-2 after persisting or repeating.
    PromotedWatch {
        batch: FlushedEpisode,
        verdict: Tier1Verdict,
        recent_episodes: Vec<String>,
    },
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
        event: EntitiesEvent,
        phase: SyncPhase,
    },
    GetTier1Context {
        now: DateTime<Utc>,
        reply: oneshot::Sender<Tier1Context>,
    },
    RecordTier1Error,
    RecordIgnore {
        summary: String,
    },
    RecordWatch {
        entities_of_interest: Vec<String>,
        event_entities: Vec<String>,
        urgent_entities: BTreeSet<String>,
        reason: String,
        note: String,
        now: DateTime<Utc>,
    },
    AdmitEscalation {
        has_urgent: bool,
        event_entities: Vec<String>,
        label: String,
        now: DateTime<Utc>,
        reply: oneshot::Sender<EscalationAdmission>,
    },
    RecordTier2Error {
        label: String,
    },
    RecordTier2Verdict {
        outcome: Tier2Outcome,
        now: DateTime<Utc>,
        reply: oneshot::Sender<BTreeSet<String>>,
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
    /// Send a WebSocket event to the actor with async backpressure so events are never silently
    /// dropped. Returns `false` if the actor channel closed.
    pub async fn send_ws_event(&self, event: EntitiesEvent, phase: SyncPhase) -> bool {
        self.tx
            .send(EngineMsg::WsEvent { event, phase })
            .await
            .is_ok()
    }

    /// Send updated entity registry aliases to the actor with async backpressure.
    /// Returns `false` if the actor channel closed.
    pub async fn send_aliases(&self, aliases: HashMap<String, Vec<String>>) -> bool {
        self.tx
            .send(EngineMsg::AliasesLoaded(aliases))
            .await
            .is_ok()
    }

    /// Send a WebSocket event without awaiting (for synchronous tests/callers).
    pub fn try_send_ws_event(&self, event: EntitiesEvent, phase: SyncPhase) -> bool {
        if self
            .tx
            .try_send(EngineMsg::WsEvent { event, phase })
            .is_err()
        {
            warn!("State engine queue full or closed; dropping WebSocket event");
            return false;
        }
        true
    }

    /// Send updated entity registry aliases without awaiting (for synchronous tests/callers).
    pub fn try_send_aliases(&self, aliases: HashMap<String, Vec<String>>) -> bool {
        if self.tx.try_send(EngineMsg::AliasesLoaded(aliases)).is_err() {
            warn!("State engine queue full or closed; dropping alias update");
            return false;
        }
        true
    }

    async fn ask<R>(&self, make_msg: impl FnOnce(oneshot::Sender<R>) -> EngineMsg) -> Option<R> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(make_msg(reply)).await.ok()?;
        rx.await.ok()
    }

    pub async fn tier1_context(&self, now: DateTime<Utc>) -> Option<Tier1Context> {
        self.ask(|reply| EngineMsg::GetTier1Context { now, reply })
            .await
    }

    pub async fn admit_escalation(
        &self,
        has_urgent: bool,
        event_entities: Vec<String>,
        label: String,
        now: DateTime<Utc>,
    ) -> Option<EscalationAdmission> {
        self.ask(|reply| EngineMsg::AdmitEscalation {
            has_urgent,
            event_entities,
            label,
            now,
            reply,
        })
        .await
    }

    pub async fn record_tier2_verdict(
        &self,
        outcome: Tier2Outcome,
        now: DateTime<Utc>,
    ) -> BTreeSet<String> {
        self.ask(|reply| EngineMsg::RecordTier2Verdict {
            outcome,
            now,
            reply,
        })
        .await
        .unwrap_or_default()
    }

    pub async fn daemon_status(&self) -> Option<DaemonStatus> {
        self.ask(|reply| EngineMsg::Status(StatusRequest::Status(reply)))
            .await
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

enum DbWrite {
    SaveClearances(crate::storage::BenignClearanceSnapshot),
    SaveWatchdog(crate::storage::WatchdogSnapshot),
    ApplyLearnedFeedback { fps: Vec<String>, ts: DateTime<Utc> },
}

fn run_db_write(alerts: &AlertManager, job: DbWrite) {
    match job {
        DbWrite::SaveClearances(snapshot) => {
            if let Err(err) = alerts.store().save_benign_clearances(&snapshot) {
                warn!(error = %err, "Failed to persist benign clearances");
            }
        }
        DbWrite::SaveWatchdog(snapshot) => {
            if let Err(err) = alerts.store().save_watchdog_state(&snapshot) {
                warn!(error = %err, "Failed to persist watchdog state");
            }
        }
        DbWrite::ApplyLearnedFeedback { fps, ts } => {
            for fp in fps {
                if let Some(learned) = alerts.apply_learned_baseline(&fp) {
                    info!(fingerprint = %fp, "Learned baseline pattern from feedback");
                    alerts.append_journal_entry(
                        ts,
                        &JournalEntry::BaselineLearned {
                            fingerprint: &fp,
                            note: &learned,
                        },
                    );
                }
            }
        }
    }
}

fn spawn_db_writer(
    alerts: AlertManager,
    mut db_rx: mpsc::UnboundedReceiver<DbWrite>,
) -> tokio::task::JoinHandle<()> {
    // Wait asynchronously between jobs so no blocking-pool thread stays pinned while idle
    // (which also keeps Tokio's paused-time auto-advance working in tests).
    tokio::spawn(async move {
        while let Some(job) = db_rx.recv().await {
            let alerts = alerts.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || run_db_write(&alerts, job)).await
            {
                warn!(error = %err, "DB writer blocking task failed");
            }
        }
    })
}

/// Single-owner actor holding all live entity, filter, coalescer, watchdog, watch, and clearance state.
pub struct StateEngine {
    shadow: ShadowState,
    filter: TelemetryFilter,
    coalescer: EpisodeCoalescer,
    watchdog: SyntheticWatchdog,
    watch_tracker: WatchTracker,
    clearances: BenignClearanceTracker,
    persist_clearances: bool,
    persist_watchdog: bool,
    tier1_counts: Tier1Counts,
    recent_episodes: VecDeque<String>,
    in_flight_entities: HashMap<String, usize>,
    recent_cap: usize,
    rules_loader: Option<RulesLoader>,
    started_at: Instant,
    alerts: AlertManager,
    ws_connected_rx: watch::Receiver<bool>,
}

impl std::fmt::Debug for StateEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateEngine")
            .field("entity_count", &self.shadow.entity_count())
            .field("alias_count", &self.shadow.alias_count())
            .field("queued_events", &self.coalescer.len())
            .field("pending_watches", &self.watch_tracker.pending_count())
            .field("in_flight_entities", &self.in_flight_entities)
            .field("tier1_counts", &self.tier1_counts)
            .field("recent_cap", &self.recent_cap)
            .field("has_rules_loader", &self.rules_loader.is_some())
            .finish_non_exhaustive()
    }
}

impl StateEngine {
    #[must_use]
    pub fn new(alerts: AlertManager, ws_connected_rx: watch::Receiver<bool>) -> Self {
        let recent_cap = 5;
        Self {
            shadow: ShadowState::new(),
            filter: TelemetryFilter::new(),
            coalescer: EpisodeCoalescer::default(),
            watchdog: SyntheticWatchdog::new(),
            watch_tracker: WatchTracker::new(),
            clearances: BenignClearanceTracker::default(),
            persist_clearances: false,
            persist_watchdog: false,
            tier1_counts: Tier1Counts::default(),
            recent_episodes: VecDeque::with_capacity(recent_cap),
            in_flight_entities: HashMap::new(),
            recent_cap,
            rules_loader: None,
            started_at: Instant::now(),
            alerts,
            ws_connected_rx,
        }
    }

    #[must_use]
    pub fn in_flight_is_empty(&self) -> bool {
        self.in_flight_entities.is_empty()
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
    pub fn with_watch_tracker(mut self, watch_tracker: WatchTracker) -> Self {
        self.watch_tracker = watch_tracker;
        self
    }

    #[must_use]
    pub fn with_clearances(mut self, clearances: BenignClearanceTracker) -> Self {
        self.clearances = clearances;
        self
    }

    #[must_use]
    pub fn with_rules_loader(mut self, rules_loader: RulesLoader) -> Self {
        self.rules_loader = Some(rules_loader);
        self
    }

    /// Apply hot-reloaded [`MonitorRules`] across shadow state, filter, watchdog, and watch tracker.
    pub fn apply_rules(&mut self, rules: MonitorRules) {
        self.shadow.apply_rules(rules.household);
        self.filter.apply_rules(rules.filter);
        self.watchdog.apply_rules(rules.watchdog);
        self.watch_tracker.apply_rules(rules.watch);
    }

    fn run_watchdog_tick(&mut self, db_tx: &mpsc::UnboundedSender<DbWrite>) {
        let now_wall = Utc::now();
        let now_mono = Instant::now();
        let prev = self.persist_watchdog.then(|| self.watchdog.snapshot());
        for ev in self.watchdog.scan(&self.shadow, now_wall) {
            self.coalescer.add(ev, now_mono);
        }
        if let Some(prev) = prev {
            let current = self.watchdog.snapshot();
            if current != prev {
                let _ = db_tx.send(DbWrite::SaveWatchdog(current));
            }
        }
    }

    fn start_rules_reload(&mut self, rules_tx: &mpsc::Sender<(RulesLoader, Option<MonitorRules>)>) {
        if let Some(mut loader) = self.rules_loader.take() {
            let tx = rules_tx.clone();
            tokio::task::spawn_blocking(move || {
                let updated = loader.reload_if_changed();
                let _ = tx.blocking_send((loader, updated));
            });
        }
    }

    /// Spawn the actor onto the Tokio runtime and return its handle, worker item receiver,
    /// and join handle.
    #[must_use]
    pub fn spawn(
        mut self,
        watchdog_interval: Duration,
        mut stop_rx: watch::Receiver<bool>,
    ) -> (
        EngineHandle,
        mpsc::Receiver<WorkerItem>,
        tokio::task::JoinHandle<Self>,
    ) {
        let (tx, mut rx) = mpsc::channel(ENGINE_CHANNEL_CAPACITY);
        let (release_tx, mut release_rx) = mpsc::unbounded_channel::<Vec<String>>();
        let (episode_tx, episode_rx) = mpsc::channel(EPISODE_CHANNEL_CAPACITY);
        let (db_tx, db_rx) = mpsc::unbounded_channel::<DbWrite>();
        let (rules_tx, mut rules_rx) = mpsc::channel::<(RulesLoader, Option<MonitorRules>)>(1);
        let handle = EngineHandle { tx, release_tx };

        if self.clearances.has_store() {
            self.persist_clearances = true;
            self.clearances.detach_store();
        }
        if self.watchdog.has_store() {
            self.persist_watchdog = true;
            self.watchdog.detach_store();
        }
        let db_task = spawn_db_writer(self.alerts.clone(), db_rx);

        let task = tokio::spawn(async move {
            let mut watchdog_tick = delayed_interval(watchdog_interval.max(Duration::from_secs(1)));
            let mut rules_tick = delayed_interval(RULES_RELOAD_INTERVAL);
            let mut sd_watchdog = sd_watchdog_interval().map(delayed_interval);

            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let flush_sleep = async {
                    match self.coalescer.next_deadline() {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let watch_sleep = async {
                    match self.watch_tracker.next_deadline() {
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
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    Some(released) = release_rx.recv() => self.release_in_flight(&released),
                    msg = rx.recv() => {
                        let Some(msg) = msg else { break; };
                        if !self.handle_message(msg, &db_tx, &episode_tx).await {
                            break;
                        }
                    }
                    () = flush_sleep => {
                        if !self.flush_to_worker(&episode_tx) {
                            break;
                        }
                    }
                    () = watch_sleep => {
                        if !self.promote_due_watches(&episode_tx) {
                            break;
                        }
                    }
                    _ = watchdog_tick.tick() => self.run_watchdog_tick(&db_tx),
                    _ = rules_tick.tick() => self.start_rules_reload(&rules_tx),
                    Some((loader, updated)) = rules_rx.recv() => {
                        self.rules_loader = Some(loader);
                        if let Some(rules) = updated {
                            if let Some(loader) = &self.rules_loader {
                                info!(path = %loader.path().display(), "Hot-reloaded monitor rules");
                            }
                            self.apply_rules(rules);
                        }
                    }
                    () = sd_tick => {
                        let status_line = self.systemd_status_line();
                        sd_notify_async(&format!("WATCHDOG=1\nSTATUS={status_line}")).await;
                    }
                }
            }
            drop(db_tx);
            if let Err(err) = db_task.await {
                warn!(error = %err, "DB writer task failed while draining on shutdown");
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

    fn combined_recent_episodes(&mut self, now: DateTime<Utc>) -> Vec<String> {
        let mut combined = self.watch_tracker.active_summaries(now);
        for item in &self.recent_episodes {
            if !combined.contains(item) {
                combined.push(item.clone());
            }
        }
        combined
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
            self.shadow.entity_count(),
            self.tier1_counts.ignore,
            self.tier1_counts.log_watch,
            self.tier1_counts.escalate,
        )
    }

    /// Returns `false` when the downstream worker channel is closed and the actor should exit.
    fn flush_to_worker(&mut self, episode_tx: &mpsc::Sender<WorkerItem>) -> bool {
        let now_mono = Instant::now();
        if !self.coalescer.should_flush(now_mono) {
            return true;
        }
        let events = self.coalescer.flush();
        if events.is_empty() {
            return true;
        }
        let now_wall = Utc::now();
        let context_summary = self.shadow.build_context_summary(now_wall);
        let batch = FlushedEpisode {
            events,
            context_summary,
            flush_ts: now_wall,
        };
        match episode_tx.try_send(WorkerItem::Episode(batch)) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(WorkerItem::PromotedWatch { .. })) => true,
            Err(mpsc::error::TrySendError::Full(WorkerItem::Episode(returned))) => {
                warn!(
                    event_count = returned.events.len(),
                    cap = MAX_BACKPRESSURE_EVENTS,
                    "Episode channel full; requeuing events"
                );
                self.coalescer
                    .requeue_bounded(returned.events, now_mono, MAX_BACKPRESSURE_EVENTS);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                error!("Episode worker channel closed; initiating daemon shutdown");
                false
            }
        }
    }

    fn promote_due_watches(&mut self, episode_tx: &mpsc::Sender<WorkerItem>) -> bool {
        let now_mono = Instant::now();
        let due = self.watch_tracker.drain_due(now_mono, &self.shadow);
        if due.is_empty() {
            return true;
        }
        self.dispatch_watch_promotions(due, Utc::now(), now_mono, episode_tx)
    }

    fn dispatch_watch_promotions(
        &mut self,
        promotions: Vec<WatchPromotion>,
        now_wall: DateTime<Utc>,
        now_mono: Instant,
        episode_tx: &mpsc::Sender<WorkerItem>,
    ) -> bool {
        let mut grouped: BTreeMap<u64, Vec<WatchPromotion>> = BTreeMap::new();
        for promo in promotions {
            grouped.entry(promo.watch_id).or_default().push(promo);
        }

        let recent_episodes = self.combined_recent_episodes(now_wall);
        let context_summary = self.shadow.build_context_summary(now_wall);

        for group in grouped.into_values() {
            let mut events = Vec::with_capacity(group.len());
            let mut entities_of_interest = Vec::with_capacity(group.len());
            for promo in &group {
                let (friendly_name, aliases) = self.shadow.entity(&promo.entity_id).map_or_else(
                    || (promo.entity_id.clone(), Vec::new()),
                    |e| (e.friendly_name().into_owned(), e.aliases.clone()),
                );
                let elapsed_mins =
                    ((now_wall - promo.watched_since).as_seconds_f64() / 60.0).max(0.0);
                let detail = match promo.trigger {
                    PromotionTrigger::Persisted => format!(
                        "still '{}' {:.0} min after earlier log_watch",
                        promo.observed_state, elapsed_mins
                    ),
                    PromotionTrigger::Repeated { count } => format!(
                        "watched {count}x in window while '{}' (first watched {:.0} min ago)",
                        promo.observed_state, elapsed_mins
                    ),
                };
                entities_of_interest.push(promo.entity_id.clone());
                events.push(SemanticEvent {
                    timestamp: now_wall,
                    entity_id: promo.entity_id.clone(),
                    friendly_name,
                    kind: EventKind::WatchPersisted,
                    old_state: Some(promo.observed_state.clone()),
                    new_state: promo.observed_state.clone(),
                    detail,
                    urgent: promo.urgent,
                    aliases,
                });
            }

            let first = &group[0];
            let orig_label = if first.reason.is_empty() {
                first.note.as_str()
            } else {
                first.reason.as_str()
            };
            let trigger_desc = match first.trigger {
                PromotionTrigger::Persisted => "persisted in watched state".to_owned(),
                PromotionTrigger::Repeated { count } => format!("repeated {count}x"),
            };
            let verdict = Tier1Verdict {
                action: Tier1Action::Escalate,
                reason: format!("Auto-promoted log_watch ({trigger_desc}): {orig_label}"),
                note: first.note.clone(),
                entities_of_interest,
                raw_content: String::new(),
            };
            let item = WorkerItem::PromotedWatch {
                batch: FlushedEpisode {
                    events,
                    context_summary: context_summary.clone(),
                    flush_ts: now_wall,
                },
                verdict,
                recent_episodes: recent_episodes.clone(),
            };

            match episode_tx.try_send(item) {
                Ok(()) => {
                    self.tier1_counts.watch_promoted += 1;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    warn!(
                        entity_count = group.len(),
                        "Worker channel full; re-arming promoted watch"
                    );
                    self.watch_tracker
                        .requeue_promotions(group, now_mono + WATCH_RETRY_BACKOFF);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    error!("Episode worker channel closed; initiating daemon shutdown");
                    return false;
                }
            }
        }
        true
    }

    #[expect(
        clippy::too_many_lines,
        reason = "central single-owner actor message dispatch"
    )]
    async fn handle_message(
        &mut self,
        msg: EngineMsg,
        db_tx: &mpsc::UnboundedSender<DbWrite>,
        episode_tx: &mpsc::Sender<WorkerItem>,
    ) -> bool {
        match msg {
            EngineMsg::AliasesLoaded(aliases) => {
                let count = aliases.len();
                self.shadow.set_aliases(aliases);
                info!(entity_count = count, "Loaded entity registry aliases");
            }
            EngineMsg::WsEvent { event, phase } => {
                self.handle_ws_event(event, phase, db_tx).await;
            }
            EngineMsg::GetTier1Context { now, reply } => {
                let ctx = Tier1Context {
                    recent_episodes: self.combined_recent_episodes(now),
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
            EngineMsg::RecordWatch {
                entities_of_interest,
                event_entities,
                urgent_entities,
                reason,
                note,
                now,
            } => {
                self.tier1_counts.log_watch += 1;
                let label = if reason.is_empty() {
                    note.as_str()
                } else {
                    reason.as_str()
                };
                self.push_recent(format!("[log_watch] {label}"));
                let now_mono = Instant::now();
                let immediate = self.watch_tracker.record_watch(
                    &entities_of_interest,
                    &event_entities,
                    &urgent_entities,
                    &reason,
                    &note,
                    &self.shadow,
                    now,
                    now_mono,
                );
                if !immediate.is_empty()
                    && !self.dispatch_watch_promotions(immediate, now, now_mono, episode_tx)
                {
                    return false;
                }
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
                let valid: BTreeSet<String> = self.shadow.entities().keys().cloned().collect();
                match outcome {
                    Tier2Outcome::Alert { severity, title } => {
                        self.push_recent(format!("[alert:{severity}] {title}"));
                    }
                    Tier2Outcome::Benign {
                        event_entities,
                        entities_of_interest: _,
                        title,
                        message,
                        suggested_baseline_note,
                    } => {
                        let cleared: BTreeSet<String> = event_entities
                            .into_iter()
                            .filter(|eid| !eid.is_empty())
                            .collect();
                        let cleared_list: Vec<String> = cleared.iter().cloned().collect();
                        self.watch_tracker.clear_entities(&cleared_list);
                        let clearance_note = if !suggested_baseline_note.is_empty() {
                            suggested_baseline_note
                        } else if !title.is_empty() {
                            title.clone()
                        } else {
                            truncate_chars(&message, 160).to_owned()
                        };
                        self.clearances.record(cleared, &clearance_note, now);
                        if self.persist_clearances {
                            let _ = db_tx.send(DbWrite::SaveClearances(self.clearances.snapshot()));
                        }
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
                let now = Utc::now();
                match req {
                    StatusRequest::Status(reply) => {
                        let alerts = self.alerts.clone();
                        let mut status = DaemonStatus {
                            uptime_seconds: self.started_at.elapsed().as_secs(),
                            ws_connected: *self.ws_connected_rx.borrow(),
                            entity_count: self.shadow.entity_count(),
                            alias_count: self.shadow.alias_count(),
                            in_flight_tier2: self.in_flight_entities.values().sum(),
                            queued_episode_events: self.coalescer.len(),
                            pending_watches: self.watch_tracker.pending_count(),
                            tier1_counts: self.tier1_counts.clone(),
                            active_alerts: Vec::new(),
                            active_clearances: self.clearances.active_notes(now),
                            watchdog_active_cooldowns: self.watchdog.active_cooldown_count(),
                        };
                        tokio::spawn(async move {
                            status.active_alerts = tokio::task::spawn_blocking(move || {
                                alerts.active_fingerprints(now)
                            })
                            .await
                            .unwrap_or_default();
                            let _ = reply.send(status);
                        });
                    }
                    StatusRequest::AuditContext(reply) => {
                        let ctx = LiveAuditContext {
                            ws_connected: *self.ws_connected_rx.borrow(),
                            entity_count: self.shadow.entity_count(),
                            context_summary: self.shadow.build_context_summary(now),
                            active_clearances: self.clearances.active_notes(now),
                            valid_entities: self.shadow.entities().keys().cloned().collect(),
                        };
                        let _ = reply.send(ctx);
                    }
                }
            }
        }
        true
    }

    async fn handle_ws_event(
        &mut self,
        event: EntitiesEvent,
        phase: SyncPhase,
        db_tx: &mpsc::UnboundedSender<DbWrite>,
    ) {
        let now_wall = Utc::now();
        let now_mono = Instant::now();
        if phase == SyncPhase::Initial {
            self.shadow.reset();
        }
        let changes = self.shadow.apply_event(event, Some(now_wall));
        let ctx = self.shadow.household_context();
        if phase == SyncPhase::Initial {
            self.watch_tracker.reconcile_with_shadow(&self.shadow);
            for ch in &changes {
                if let Some(entity) = self.shadow.entity(&ch.entity_id) {
                    let _ = self.filter.process(ch, entity, &ctx, |id| {
                        self.shadow.entities().contains_key(id)
                    });
                }
            }
            info!(
                entity_count = self.shadow.entity_count(),
                "Initial entity sync complete"
            );
            let status_line = self.systemd_status_line();
            sd_notify_async(&format!("STATUS={status_line}")).await;
            return;
        }

        let mut feedback_fps = Vec::new();
        for ch in &changes {
            if ch.old_state.as_deref() != Some(ch.new_state.as_str()) {
                self.watch_tracker
                    .on_entity_state_changed(&ch.entity_id, &ch.new_state);
            }
            if ch.entity_id == self.shadow.feedback_entity()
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
            if let Some(entity) = self.shadow.entity(&ch.entity_id)
                && let Some(semantic) = self.filter.process(ch, entity, &ctx, |id| {
                    self.shadow.entities().contains_key(id)
                })
            {
                self.coalescer.add(semantic, now_mono);
            }
        }

        if !feedback_fps.is_empty() {
            let _ = db_tx.send(DbWrite::ApplyLearnedFeedback {
                fps: feedback_fps,
                ts: now_wall,
            });
        }
    }

    fn admit_escalation(
        &mut self,
        has_urgent: bool,
        event_entities: Vec<String>,
        label: &str,
        now: DateTime<Utc>,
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
        self.watch_tracker.clear_entities(&event_entities);
        for eid in &event_entities {
            *self.in_flight_entities.entry(eid.clone()).or_insert(0) += 1;
        }
        EscalationAdmission::Admitted {
            tracked_entities: event_entities,
        }
    }
}

/// Shareable episode processor bundling Tier-1, Tier-2, alert delivery, and actor dependencies.
pub struct EpisodeProcessor<T1, T2> {
    config: Arc<MonitorConfig>,
    engine: EngineHandle,
    tier1: Arc<T1>,
    tier2: Arc<T2>,
    alerts: AlertManager,
    tier2_semaphore: Option<Arc<Semaphore>>,
    completion_clock: CompletionClock,
}

impl<T1, T2> Clone for EpisodeProcessor<T1, T2> {
    fn clone(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
            engine: self.engine.clone(),
            tier1: Arc::clone(&self.tier1),
            tier2: Arc::clone(&self.tier2),
            alerts: self.alerts.clone(),
            tier2_semaphore: self.tier2_semaphore.clone(),
            completion_clock: self.completion_clock,
        }
    }
}

impl<T1, T2> EpisodeProcessor<T1, T2>
where
    T1: Tier1Evaluator + 'static,
    T2: Tier2Runner + 'static,
{
    #[must_use]
    pub fn new(
        config: Arc<MonitorConfig>,
        engine: EngineHandle,
        tier1: Arc<T1>,
        tier2: Arc<T2>,
        alerts: AlertManager,
        tier2_semaphore: Option<Semaphore>,
    ) -> Self {
        Self {
            config,
            engine,
            tier1,
            tier2,
            alerts,
            tier2_semaphore: tier2_semaphore.map(Arc::new),
            completion_clock: CompletionClock::Wall,
        }
    }

    #[must_use]
    pub const fn with_completion_clock(mut self, clock: CompletionClock) -> Self {
        self.completion_clock = clock;
        self
    }

    fn completion_ts(&self, flush_ts: DateTime<Utc>) -> DateTime<Utc> {
        match self.completion_clock {
            CompletionClock::Wall => Utc::now(),
            CompletionClock::FlushTimestamp => flush_ts,
        }
    }

    async fn append_journal_blocking(
        &self,
        ts: DateTime<Utc>,
        build_and_write: impl FnOnce(&AlertManager, DateTime<Utc>) + Send + 'static,
    ) {
        let alerts = self.alerts.clone();
        let _ = tokio::task::spawn_blocking(move || build_and_write(&alerts, ts)).await;
    }

    async fn record_tier1_watch(
        &self,
        events: Vec<SemanticEvent>,
        t1: Tier1Verdict,
        now: DateTime<Utc>,
    ) {
        let event_entities = unique_sorted_entities(&events);
        let urgent_entities: BTreeSet<String> = events
            .iter()
            .filter(|ev| ev.urgent && !ev.entity_id.is_empty())
            .map(|ev| ev.entity_id.clone())
            .collect();
        let _ = self
            .engine
            .tx
            .send(EngineMsg::RecordWatch {
                entities_of_interest: t1.entities_of_interest.clone(),
                event_entities,
                urgent_entities,
                reason: t1.reason.clone(),
                note: t1.note.clone(),
                now,
            })
            .await;
        self.append_journal_blocking(now, move |alerts, ts| {
            let event_refs = events
                .iter()
                .map(|e| JournalEventRef {
                    entity_id: &e.entity_id,
                    kind: e.kind.as_str(),
                    detail: &e.detail,
                })
                .collect();
            alerts.append_journal_entry(
                ts,
                &JournalEntry::Tier1Watch {
                    reason: &t1.reason,
                    note: &t1.note,
                    entities: &t1.entities_of_interest,
                    events: event_refs,
                },
            );
        })
        .await;
    }

    async fn record_tier1_error(&self, event_count: usize, err_str: String, now: DateTime<Utc>) {
        let _ = self.engine.tx.send(EngineMsg::RecordTier1Error).await;
        self.append_journal_blocking(now, move |alerts, ts| {
            alerts.append_journal_entry(
                ts,
                &JournalEntry::Tier1Error {
                    event_count,
                    error: &err_str,
                },
            );
        })
        .await;
    }

    /// Process a [`WorkerItem`] emitted by [`StateEngine`], either triaging a new episode through
    /// Tier-1 or dispatching a persisted/repeated watch promotion directly to Tier-2.
    pub async fn process_item(&self, item: WorkerItem, tier2_tasks: Option<&mut JoinSet<()>>) {
        match item {
            WorkerItem::Episode(batch) => self.process_episode(batch, tier2_tasks).await,
            WorkerItem::PromotedWatch {
                batch,
                verdict,
                recent_episodes,
            } => {
                info!(
                    event_count = batch.events.len(),
                    reason = %verdict.reason,
                    "Promoting persisted/repeated log_watch directly to Tier-2"
                );
                self.handle_escalation(batch, verdict, recent_episodes, tier2_tasks)
                    .await;
            }
        }
    }

    /// Process a single flushed episode: run Tier-1 triage, consult the state actor for
    /// suppression and in-flight dedup, and spawn Tier-2 escalations without blocking subsequent
    /// episodes.
    pub async fn process_episode(
        &self,
        batch: FlushedEpisode,
        tier2_tasks: Option<&mut JoinSet<()>>,
    ) {
        let FlushedEpisode {
            events,
            context_summary,
            flush_ts: now,
        } = batch;
        if events.is_empty() {
            return;
        }
        let alerts = self.alerts.clone();
        let active = tokio::task::spawn_blocking(move || alerts.active_fingerprints(now))
            .await
            .unwrap_or_default();
        let Some(t1_ctx) = self.engine.tier1_context(now).await else {
            return;
        };

        let t1 = match self
            .tier1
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
                warn!(event_count = events.len(), error = %err, "Tier-1 evaluation failed");
                self.record_tier1_error(events.len(), err.to_string(), now)
                    .await;
                return;
            }
        };

        info!(
            action = %t1.action,
            event_count = events.len(),
            reason = %t1.reason,
            "Tier-1 verdict"
        );

        match t1.action {
            Tier1Action::Ignore => {
                let summary = format!("[ignore] {}", format_episode_summary(&events, now, 4));
                let _ = self
                    .engine
                    .tx
                    .send(EngineMsg::RecordIgnore { summary })
                    .await;
            }
            Tier1Action::LogWatch => self.record_tier1_watch(events, t1, now).await,
            Tier1Action::Escalate => {
                self.handle_escalation(
                    FlushedEpisode {
                        events,
                        context_summary,
                        flush_ts: now,
                    },
                    t1,
                    t1_ctx.recent_episodes,
                    tier2_tasks,
                )
                .await;
            }
        }
    }

    async fn handle_escalation(
        &self,
        batch: FlushedEpisode,
        t1: Tier1Verdict,
        recent_episodes: Vec<String>,
        tier2_tasks: Option<&mut JoinSet<()>>,
    ) {
        let FlushedEpisode {
            events,
            context_summary,
            flush_ts: now,
        } = batch;
        let has_urgent = events.iter().any(|ev| ev.urgent);
        let event_entities = unique_sorted_entities(&events);
        let Some(admission) = self
            .engine
            .admit_escalation(has_urgent, event_entities, t1.label().to_owned(), now)
            .await
        else {
            return;
        };

        let tracked_entities = match admission {
            EscalationAdmission::SuppressedBenign { ref entities }
            | EscalationAdmission::SuppressedInFlight { ref entities } => {
                let in_flight = matches!(admission, EscalationAdmission::SuppressedInFlight { .. });
                info!(
                    entities = %entities.join(","),
                    in_flight,
                    "Suppressing repeat Tier-1 escalation"
                );
                let t1_reason = t1.reason.clone();
                let suppressed_entities = entities.clone();
                self.append_journal_blocking(now, move |alerts, ts| {
                    alerts.append_journal_entry(
                        ts,
                        &JournalEntry::Tier1Suppressed {
                            reason: &t1_reason,
                            entities: &suppressed_entities,
                            in_flight,
                        },
                    );
                })
                .await;
                return;
            }
            EscalationAdmission::Admitted { tracked_entities } => tracked_entities,
        };

        let guard = self.engine.release_guard(tracked_entities);
        let processor = self.clone();
        let fut = async move {
            processor
                .run_tier2_escalation(events, context_summary, t1, recent_episodes, now, guard)
                .await;
        };
        if let Some(tasks) = tier2_tasks {
            tasks.spawn(fut);
        } else {
            fut.await;
        }
    }

    async fn run_tier2_escalation(
        self,
        events: Vec<SemanticEvent>,
        context_summary: String,
        t1: Tier1Verdict,
        recent_list: Vec<String>,
        flush_ts: DateTime<Utc>,
        in_flight_guard: InFlightGuard,
    ) {
        let _guard = in_flight_guard;
        let permit = if let Some(sem) = &self.tier2_semaphore {
            sem.acquire().await.ok()
        } else {
            None
        };

        let t2_result = self
            .tier2
            .investigate_escalation(&events, &context_summary, &t1, &recent_list)
            .await;
        drop(permit);
        let done_ts = self.completion_ts(flush_ts);

        let t2 = match t2_result {
            Ok(verdict) => verdict,
            Err(err) => {
                error!(error = %err, "Tier-2 investigation failed");
                let _ = self
                    .engine
                    .tx
                    .send(EngineMsg::RecordTier2Error {
                        label: t1.label().to_owned(),
                    })
                    .await;
                let err_str = err.to_string();
                let t1_reason = t1.reason.clone();
                self.append_journal_blocking(done_ts, move |alerts, ts| {
                    alerts.append_journal_entry(
                        ts,
                        &JournalEntry::Tier2Error {
                            tier1_reason: &t1_reason,
                            error: &err_str,
                        },
                    );
                })
                .await;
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
        let valid_entities = self.engine.record_tier2_verdict(outcome, done_ts).await;

        let notified = match self
            .alerts
            .dispatch(&t2, done_ts, Some(&valid_entities), LearnButton::Include)
            .await
        {
            Ok(sent) => sent,
            Err(err) => {
                error!(error = %err, "Alert webhook dispatch failed");
                false
            }
        };
        let saved_transcript = archive_benign_transcript(&self.config, &t2).await;

        info!(
            alert = t2.alert,
            severity = %t2.severity,
            fingerprint = %t2.fingerprint,
            notified,
            actions = t2.proposed_actions.len(),
            "Tier-2 verdict"
        );
        let t1_reason = t1.reason.clone();
        self.append_journal_blocking(done_ts, move |alerts, ts| {
            alerts.append_journal_entry(
                ts,
                &JournalEntry::Tier2Escalation {
                    tier1_reason: &t1_reason,
                    proposed_actions: &t2.proposed_actions,
                    verdict: VerdictJournal::from_verdict(
                        &t2,
                        saved_transcript.as_deref(),
                        notified,
                    ),
                },
            );
        })
        .await;
    }
}

fn delayed_interval(period: Duration) -> tokio::time::Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.reset();
    tick
}

fn build_components(
    config: &MonitorConfig,
) -> Result<(Tier1Watcher, Tier2Investigator<ProcessRunner>, AlertManager), DaemonError> {
    let client = build_http_client().map_err(Tier1Error::Http)?;
    let store = MonitorStore::open_with_legacy_migration(
        config.db_file(),
        Some(&config.state_file()),
        Some(&config.journal_file()),
    )?;
    let tier1 = Tier1Watcher::with_client(
        &config.llama_url,
        config.baseline_file(),
        config.tier1_timeout,
        client.clone(),
    );
    let tier2 = Tier2Investigator::from_config(config);
    let alerts = AlertManager::from_config(config, store, client);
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

async fn archive_conversation(
    config: &MonitorConfig,
    conversation_id: &str,
    fingerprint: &str,
) -> Option<String> {
    if conversation_id.is_empty() {
        return None;
    }
    archive_and_clean_conversation(
        &config.agy_bin,
        conversation_id,
        fingerprint,
        config.transcripts_dir(),
        None,
        config.max_saved_transcripts,
        &ProcessRunner,
    )
    .await
    .map(|p| p.to_string_lossy().into_owned())
}

async fn archive_benign_transcript(
    config: &MonitorConfig,
    verdict: &Tier2Verdict,
) -> Option<String> {
    if verdict.alert {
        return None;
    }
    archive_conversation(config, &verdict.conversation_id, &verdict.fingerprint).await
}

fn read_trimmed_or_empty(path: &Path) -> Result<String, io::Error> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.trim().to_owned()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err),
    }
}

fn log_mcp_sync(config: &MonitorConfig) {
    match sync_readonly_mcp_config(
        &config.global_mcp_config_file,
        config.workspace_mcp_config_file(),
    ) {
        Ok(true) => info!(
            path = %config.workspace_mcp_config_file().display(),
            "Synced read-only MCP config"
        ),
        Ok(false) => warn!(
            path = %config.global_mcp_config_file.display(),
            "Global MCP config did not contain ha-mcp; leaving workspace MCP config unchanged"
        ),
        Err(err) => warn!(error = %err, "Failed to sync read-only MCP config"),
    }
}

/// Supervise top-level daemon tasks so any unexpected exit or panic triggers coordinated shutdown
/// and surfaces [`DaemonError::TaskFailed`] instead of leaving a zombie daemon alive.
///
/// # Errors
///
/// Returns [`DaemonError::TaskFailed`] if any task panics or exits before `stop_tx` signals stop.
pub async fn supervise_tasks(
    mut supervisor: JoinSet<Result<&'static str, tokio::task::JoinError>>,
    stop_tx: &watch::Sender<bool>,
    drain_timeout: Duration,
) -> Result<(), DaemonError> {
    let mut failure: Option<String> = None;
    if let Some(first) = supervisor.join_next().await {
        match first {
            Ok(Ok(name)) => {
                if !*stop_tx.borrow() {
                    error!(
                        task = name,
                        "Daemon task exited unexpectedly; initiating shutdown"
                    );
                    failure = Some(format!("task '{name}' exited unexpectedly"));
                }
            }
            Ok(Err(join_err)) => {
                error!(error = %join_err, "Daemon task panicked; initiating shutdown");
                failure = Some(format!("task panicked: {join_err}"));
            }
            Err(join_err) => {
                error!(error = %join_err, "Supervisor wrapper failed; initiating shutdown");
                failure = Some(format!("supervisor wrapper failed: {join_err}"));
            }
        }
        let _ = stop_tx.send(true);
    }

    let drain = async {
        while let Some(res) = supervisor.join_next().await {
            match res {
                Ok(Err(join_err)) => {
                    error!(error = %join_err, "Daemon task panicked during shutdown");
                    if failure.is_none() {
                        failure = Some(format!("task panicked during shutdown: {join_err}"));
                    }
                }
                Err(join_err) if !join_err.is_cancelled() => {
                    error!(error = %join_err, "Supervisor wrapper failed during shutdown");
                    if failure.is_none() {
                        failure = Some(format!("supervisor wrapper failed: {join_err}"));
                    }
                }
                Ok(Ok(_)) | Err(_) => {}
            }
        }
    };
    if tokio::time::timeout(drain_timeout, drain).await.is_err() {
        warn!(
            timeout_secs = drain_timeout.as_secs(),
            "Timed out draining daemon tasks; aborting remaining"
        );
        supervisor.abort_all();
        while supervisor.join_next().await.is_some() {}
    }
    failure.map_or(Ok(()), |msg| Err(DaemonError::TaskFailed(msg)))
}

#[must_use]
pub fn format_episode_summary(
    events: &[SemanticEvent],
    now: DateTime<Utc>,
    max_items: usize,
) -> String {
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
    let init_cfg = config.clone();
    let (token, tier1, tier2, alerts, clearances, watchdog, rules_loader, initial_rules) =
        tokio::task::spawn_blocking(move || -> Result<_, DaemonError> {
            let token = match fs::read_to_string(&init_cfg.ha_token_file) {
                Ok(text) => text.trim().to_owned(),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(DaemonError::MissingTokenFile(init_cfg.ha_token_file));
                }
                Err(err) => return Err(DaemonError::Io(err)),
            };
            if token.is_empty() {
                return Err(DaemonError::EmptyTokenFile(init_cfg.ha_token_file));
            }
            log_mcp_sync(&init_cfg);
            let (tier1, tier2, alerts) = build_components(&init_cfg)?;
            let clearances = BenignClearanceTracker::new(
                init_cfg.tier2_benign_cooldown,
                init_cfg.tier2_clearance_ttl,
                6,
            )
            .with_store(alerts.store().clone(), Utc::now());
            let mut rules_loader = RulesLoader::new(init_cfg.rules_file());
            let initial_rules = rules_loader.load_initial();
            let watchdog = SyntheticWatchdog::with_rules(initial_rules.watchdog.clone())
                .with_store(alerts.store().clone());
            Ok((
                token,
                tier1,
                tier2,
                alerts,
                clearances,
                watchdog,
                rules_loader,
                initial_rules,
            ))
        })
        .await
        .map_err(|err| DaemonError::TaskFailed(format!("daemon initialization failed: {err}")))??;

    let ws_url = config.ha_websocket_url()?;
    let tier1 = Arc::new(tier1);
    let tier2 = Arc::new(tier2);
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
    let sig_task = tokio::spawn(async move {
        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
        }
        let _ = sig_stop_tx.send(true);
    });

    let engine = StateEngine::new(alerts.clone(), ws_connected_rx)
        .with_shadow(ShadowState::with_rules(initial_rules.household))
        .with_filter(TelemetryFilter::with_rules(initial_rules.filter))
        .with_coalescer(coalescer)
        .with_watchdog(watchdog)
        .with_watch_tracker(WatchTracker::with_rules(initial_rules.watch))
        .with_clearances(clearances)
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

    // WebSocket loop task with async backpressure so events/aliases are never silently dropped.
    let ws_engine = engine_handle.clone();
    let mut ws_stop_rx = stop_rx.clone();
    let ws_task = tokio::spawn(async move {
        let alias_engine = ws_engine.clone();
        let alias_stop = ws_stop_rx.clone();
        let on_aliases = move |aliases: HashMap<String, Vec<String>>| {
            let eng = alias_engine.clone();
            let mut stop = alias_stop.clone();
            async move {
                tokio::select! {
                    _ = stop.changed() => false,
                    ok = eng.send_aliases(aliases) => ok,
                }
            }
        };
        let event_stop = ws_stop_rx.clone();
        let on_event = move |event: EntitiesEvent, phase: SyncPhase| {
            let eng = ws_engine.clone();
            let mut stop = event_stop.clone();
            async move {
                tokio::select! {
                    _ = stop.changed() => false,
                    ok = eng.send_ws_event(event, phase) => ok,
                }
            }
        };
        run_websocket_loop(
            &ws_url,
            &token,
            WsLoopConfig::default(),
            &mut ws_stop_rx,
            Some(&ws_connected_tx),
            on_event,
            Some(on_aliases),
        )
        .await;
    });

    // Worker task draining flushed episodes serially through Tier-1 and spawning bounded Tier-2.
    let processor = EpisodeProcessor::new(
        Arc::new(config.clone()),
        engine_handle,
        tier1,
        tier2,
        alerts,
        Some(Semaphore::new(MAX_CONCURRENT_TIER2)),
    );
    let mut worker_stop_rx = stop_rx;
    let worker_task = tokio::spawn(async move {
        let mut tier2_tasks = JoinSet::new();
        while !*worker_stop_rx.borrow() {
            while let Some(res) = tier2_tasks.try_join_next() {
                if let Err(err) = res {
                    error!(error = %err, "Tier-2 task failed");
                }
            }
            let item = tokio::select! {
                changed = worker_stop_rx.changed() => {
                    if changed.is_err() || *worker_stop_rx.borrow() {
                        break;
                    }
                    continue;
                }
                received = episode_rx.recv() => received,
            };
            let Some(item) = item else {
                break;
            };
            // Cancel in-flight Tier-1 HTTP immediately on shutdown.
            tokio::select! {
                changed = worker_stop_rx.changed() => {
                    if changed.is_err() || *worker_stop_rx.borrow() {
                        break;
                    }
                }
                () = processor.process_item(item, Some(&mut tier2_tasks)) => {}
            }
        }
        tier2_tasks.abort_all();
        while tier2_tasks.join_next().await.is_some() {}
    });

    let mut supervisor = JoinSet::new();
    supervisor.spawn(async move { engine_task.await.map(|_| "engine") });
    supervisor.spawn(async move { ws_task.await.map(|()| "ws") });
    supervisor.spawn(async move { worker_task.await.map(|()| "worker") });
    supervisor.spawn(async move { status_task.await.map(|()| "status") });
    supervisor.spawn(async move { status_forward_task.await.map(|()| "status_forward") });
    let result = supervise_tasks(supervisor, &stop_tx, SHUTDOWN_DRAIN_TIMEOUT).await;
    sig_task.abort();
    sd_notify_async("STOPPING=1").await;
    result
}

async fn handoff_audit_followup<T2: Tier2Runner>(
    config: &MonitorConfig,
    tier2: &T2,
    alerts: &AlertManager,
    verdict: &Tier2Verdict,
) -> Result<String, DaemonError> {
    let init_cfg = config.clone();
    let init_alerts = alerts.clone();
    let (saved_id, saved_project) =
        tokio::task::spawn_blocking(move || -> Result<_, DaemonError> {
            Ok((
                read_trimmed_or_empty(&init_cfg.audit_followup_conversation_id_file())?,
                init_alerts.audit_followup_conversation_project(),
            ))
        })
        .await
        .map_err(|err| DaemonError::TaskFailed(format!("audit follow-up init failed: {err}")))??;

    let configured_project = config.agy_project.as_deref().unwrap_or("");
    let resume_id =
        (!saved_id.is_empty() && saved_project == configured_project).then_some(saved_id.as_str());
    let (conv_id, _) = tier2
        .post_audit_followup(verdict, resume_id, &config.curator_model)
        .await?;
    if conv_id.is_empty() || !is_valid_conversation_id(&conv_id) {
        return Ok(String::new());
    }
    let write_id = conv_id != saved_id;
    let followup_path = config.audit_followup_conversation_id_file();
    let conv_bytes = format!("{conv_id}\n");
    let meta_alerts = alerts.clone();
    let project_owned = configured_project.to_owned();
    tokio::task::spawn_blocking(move || -> Result<(), DaemonError> {
        if write_id {
            write_atomic(&followup_path, conv_bytes.as_bytes(), None)?;
        }
        meta_alerts.record_audit_followup_conversation_project(&project_owned);
        Ok(())
    })
    .await
    .map_err(|err| {
        DaemonError::TaskFailed(format!("audit follow-up metadata write failed: {err}"))
    })??;
    Ok(conv_id)
}

/// Execute a scheduled deep audit using an injectable [`Tier2Runner`].
///
/// Actionable findings are handed off into the rolling write-capable Antigravity follow-up thread
/// (so Antigravity itself handles notifications and interactive follow-up) rather than posting a
/// Home Assistant alert webhook.
///
/// # Errors
///
/// Returns [`DaemonError`] if the audit, follow-up handoff, or SQLite persistence fails.
pub async fn run_audit_with<T2: Tier2Runner>(
    config: &MonitorConfig,
    tier2: &T2,
    alerts: &AlertManager,
    live_context: Option<&LiveAuditContext>,
) -> Result<(), DaemonError> {
    let now = Utc::now();
    let (journal_excerpt, active) = {
        let a = alerts.clone();
        tokio::task::spawn_blocking(move || {
            (
                a.read_audit_journal_summary(100, DEFAULT_AUDIT_JOURNAL_MAX_BYTES),
                a.active_fingerprints(now),
            )
        })
        .await
        .map_err(|err| DaemonError::TaskFailed(format!("audit DB read failed: {err}")))?
    };
    let verdict = tier2
        .run_deep_audit(&journal_excerpt, &active, live_context)
        .await?;
    if !verdict.suggested_baseline_note.is_empty() {
        let a = alerts.clone();
        let note = verdict.suggested_baseline_note.clone();
        let fp = verdict.fingerprint.clone();
        let _ = tokio::task::spawn_blocking(move || a.record_baseline_note(&note, &fp)).await;
    }

    let should_notify = {
        let a = alerts.clone();
        let v = verdict.clone();
        tokio::task::spawn_blocking(move || a.should_notify(&v, now))
            .await
            .map_err(|err| DaemonError::TaskFailed(format!("audit cooldown check failed: {err}")))?
    };

    let (notified, followup_conv_id) = if should_notify {
        let conv_id = handoff_audit_followup(config, tier2, alerts, &verdict).await?;
        alerts
            .record_alert_sent(&verdict, now, LearnButton::Omit)
            .await?;
        (true, conv_id)
    } else {
        (false, String::new())
    };

    let should_archive_raw = (!verdict.alert || !should_notify || !followup_conv_id.is_empty())
        && followup_conv_id != verdict.conversation_id;
    let saved_transcript = if should_archive_raw {
        archive_conversation(config, &verdict.conversation_id, &verdict.fingerprint).await
    } else {
        None
    };

    let a = alerts.clone();
    let mut verdict_for_log = verdict.clone();
    if !followup_conv_id.is_empty() {
        verdict_for_log
            .conversation_id
            .clone_from(&followup_conv_id);
    }
    let saved_for_journal = saved_transcript.clone();
    tokio::task::spawn_blocking(move || {
        a.append_journal_entry(
            now,
            &JournalEntry::DeepAudit {
                verdict: VerdictJournal::from_verdict(
                    &verdict_for_log,
                    saved_for_journal.as_deref(),
                    notified,
                ),
            },
        );
    })
    .await
    .map_err(|err| DaemonError::TaskFailed(format!("audit journal write failed: {err}")))?;
    info!(
        alert = verdict.alert,
        severity = %verdict.severity,
        fingerprint = %verdict.fingerprint,
        followup_conversation_id = %followup_conv_id,
        notified,
        "Deep audit complete"
    );
    Ok(())
}

/// Execute a scheduled deep audit, opportunistically querying the live daemon for current context.
///
/// # Errors
///
/// Returns [`DaemonError`] if building components, auditing, or dispatching fails.
pub async fn run_audit(config: &MonitorConfig) -> Result<(), DaemonError> {
    let init_cfg = config.clone();
    let (_, tier2, alerts) = tokio::task::spawn_blocking(move || {
        log_mcp_sync(&init_cfg);
        build_components(&init_cfg)
    })
    .await
    .map_err(|err| DaemonError::TaskFailed(format!("audit init failed: {err}")))??;
    let live_ctx = query_live_audit_context(&config.status_socket_file()).await;
    run_audit_with(config, &tier2, &alerts, live_ctx.as_ref()).await
}

struct BaselineReviewInputs {
    suggested_notes: Vec<String>,
    digest: String,
    last_hash: String,
    curator_id: String,
    curator_project: String,
    baseline_text: String,
}

async fn load_baseline_review_inputs(
    config: &MonitorConfig,
    alerts: &AlertManager,
) -> Result<BaselineReviewInputs, DaemonError> {
    let init_cfg = config.clone();
    let init_alerts = alerts.clone();
    tokio::task::spawn_blocking(move || -> Result<_, DaemonError> {
        let suggested_notes = init_alerts.read_suggested_notes();
        let digest = format!(
            "{:x}",
            Sha256::digest(suggested_notes.join("\n").as_bytes())
        );
        let last_hash = init_alerts.last_reviewed_notes_hash();
        let curator_id = read_trimmed_or_empty(&init_cfg.curator_conversation_id_file())?;
        let curator_project = init_alerts.curator_conversation_project();
        let baseline_text = read_trimmed_or_empty(&init_cfg.baseline_file())?;
        Ok(BaselineReviewInputs {
            suggested_notes,
            digest,
            last_hash,
            curator_id,
            curator_project,
            baseline_text,
        })
    })
    .await
    .map_err(|err| DaemonError::TaskFailed(format!("baseline review init failed: {err}")))?
}

/// Execute baseline notes review using an injectable [`Tier2Runner`] and send an informational
/// nudge.
///
/// # Errors
///
/// Returns [`DaemonError`] if reading files, invoking `agy`, or posting the nudge fails.
pub async fn run_baseline_review_with<T2: Tier2Runner>(
    config: &MonitorConfig,
    tier2: &T2,
    alerts: &AlertManager,
    force: bool,
) -> Result<(), DaemonError> {
    let BaselineReviewInputs {
        suggested_notes,
        digest,
        last_hash,
        curator_id,
        curator_project,
        baseline_text,
    } = load_baseline_review_inputs(config, alerts).await?;

    if suggested_notes.is_empty() {
        info!("No suggested baseline notes to review");
        return Ok(());
    }
    if !force && digest == last_hash {
        info!("Suggested baseline notes unchanged since last review; skipping");
        return Ok(());
    }

    let configured_project = config.agy_project.as_deref().unwrap_or("");
    let resume_id = (!curator_id.is_empty() && curator_project == configured_project)
        .then_some(curator_id.as_str());
    let (conv_id, _) = tier2
        .run_baseline_review(
            &baseline_text,
            &suggested_notes,
            resume_id,
            &config.curator_model,
        )
        .await?;
    if !conv_id.is_empty() && is_valid_conversation_id(&conv_id) {
        let write_id = conv_id != curator_id;
        let curator_path = config.curator_conversation_id_file();
        let conv_bytes = format!("{conv_id}\n");
        let meta_alerts = alerts.clone();
        let project_owned = configured_project.to_owned();
        tokio::task::spawn_blocking(move || -> Result<(), DaemonError> {
            if write_id {
                write_atomic(&curator_path, conv_bytes.as_bytes(), None)?;
            }
            meta_alerts.record_curator_conversation_project(&project_owned);
            Ok(())
        })
        .await
        .map_err(|err| {
            DaemonError::TaskFailed(format!("curator metadata write failed: {err}"))
        })??;
    }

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
    if notified {
        let a = alerts.clone();
        let digest_owned = digest.clone();
        tokio::task::spawn_blocking(move || a.record_reviewed_notes_hash(&digest_owned))
            .await
            .map_err(|err| DaemonError::TaskFailed(format!("review hash write failed: {err}")))?;
    } else {
        warn!(
            note_count = count,
            "Baseline review nudge was not delivered; leaving reviewed notes hash unrecorded so the next run retries"
        );
    }
    let a = alerts.clone();
    let conv_for_journal = conv_id.clone();
    tokio::task::spawn_blocking(move || {
        a.append_journal_entry(
            Utc::now(),
            &JournalEntry::BaselineReview {
                note_count: count,
                conversation_id: &conv_for_journal,
                notified,
            },
        );
    })
    .await
    .map_err(|err| DaemonError::TaskFailed(format!("review journal write failed: {err}")))?;
    info!(
        conversation_id = %conv_id,
        note_count = count,
        notified,
        "Baseline review posted"
    );
    Ok(())
}

/// Execute baseline notes review using `agy` and send an informational nudge.
///
/// # Errors
///
/// Returns [`DaemonError`] if building components, reading files, invoking `agy`, or posting the
/// nudge fails.
pub async fn run_baseline_review(config: &MonitorConfig, force: bool) -> Result<(), DaemonError> {
    let init_cfg = config.clone();
    let (_, tier2, alerts) = tokio::task::spawn_blocking(move || build_components(&init_cfg))
        .await
        .map_err(|err| DaemonError::TaskFailed(format!("baseline review init failed: {err}")))??;
    run_baseline_review_with(config, &tier2, &alerts, force).await
}
