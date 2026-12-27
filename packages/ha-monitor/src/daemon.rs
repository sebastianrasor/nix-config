//! Orchestration loop for the two-tier HA anomaly monitor daemon.
//!
//! Uses a single-owner Tokio state-engine actor for `ShadowState`, `TelemetryFilter`,
//! `EpisodeCoalescer`, `SyntheticWatchdog`, and `BenignClearanceTracker` (no hot-path mutexes
//! and no 500 ms polling loop), fed by bounded channels with explicit backpressure.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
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

use crate::alerts::{AlertError, AlertManager};
use crate::clearance::{BenignClearanceTracker, is_never_suppress_domain};
use crate::coalescer::EpisodeCoalescer;
use crate::config::{ConfigError, MonitorConfig};
use crate::filter::{SemanticEvent, TelemetryFilter};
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
    archive_and_clean_conversation, sync_readonly_mcp_config,
};
use crate::watchdog::SyntheticWatchdog;
use crate::ws_client::{SyncPhase, WsLoopConfig, run_websocket_loop};
use crate::{
    Severity, build_http_client, entity_object_id, format_local_time, truncate_chars, write_atomic,
};

const ENGINE_CHANNEL_CAPACITY: usize = 256;
const EPISODE_CHANNEL_CAPACITY: usize = 32;
const MAX_BACKPRESSURE_EVENTS: usize = 200;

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
}

/// Flushed episode batch emitted by the state-engine actor to the Tier-1/Tier-2 worker.
#[derive(Debug, Clone)]
pub struct FlushedEpisode {
    pub events: Vec<SemanticEvent>,
    pub context_summary: String,
    pub flush_ts: DateTime<Utc>,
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
        label: String,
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
    /// Send a WebSocket event to the actor, dropping only if the actor queue is full or closed.
    pub fn try_send_ws_event(&self, event: EntitiesEvent, phase: SyncPhase) {
        if self
            .tx
            .try_send(EngineMsg::WsEvent { event, phase })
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

/// Single-owner actor holding all live entity, filter, coalescer, watchdog, and clearance state.
pub struct StateEngine {
    shadow: ShadowState,
    filter: TelemetryFilter,
    coalescer: EpisodeCoalescer,
    watchdog: SyntheticWatchdog,
    clearances: BenignClearanceTracker,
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
            clearances: BenignClearanceTracker::default(),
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
    pub fn with_clearances(mut self, clearances: BenignClearanceTracker) -> Self {
        self.clearances = clearances;
        self
    }

    #[must_use]
    pub fn with_rules_loader(mut self, rules_loader: RulesLoader) -> Self {
        self.rules_loader = Some(rules_loader);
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
            let mut watchdog_tick = delayed_interval(watchdog_interval.max(Duration::from_secs(1)));
            let mut rules_tick = delayed_interval(Duration::from_secs(30));
            let mut sd_watchdog = sd_watchdog_interval().map(delayed_interval);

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
                        let now_wall = Utc::now();
                        let now_mono = Instant::now();
                        for ev in self.watchdog.scan(&self.shadow, now_wall) {
                            self.coalescer.add(ev, now_mono);
                        }
                    }
                    _ = rules_tick.tick() => {
                        if let Some(loader) = &mut self.rules_loader
                            && let Some(updated) = loader.reload_if_changed()
                        {
                            info!(path = %loader.path().display(), "Hot-reloaded monitor rules");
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
            self.shadow.entity_count(),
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
        let now_wall = Utc::now();
        let context_summary = self.shadow.build_context_summary(now_wall);
        let batch = FlushedEpisode {
            events,
            context_summary,
            flush_ts: now_wall,
        };
        if let Err(mpsc::error::TrySendError::Full(returned)) = episode_tx.try_send(batch) {
            warn!(
                event_count = returned.events.len(),
                cap = MAX_BACKPRESSURE_EVENTS,
                "Episode channel full; requeuing events"
            );
            self.coalescer
                .requeue_bounded(returned.events, now_mono, MAX_BACKPRESSURE_EVENTS);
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
                info!(entity_count = count, "Loaded entity registry aliases");
            }
            EngineMsg::WsEvent { event, phase } => {
                self.handle_ws_event(event, phase).await;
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
                let valid: BTreeSet<String> = self.shadow.entities().keys().cloned().collect();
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
                        let mut cleared: BTreeSet<String> = event_entities.into_iter().collect();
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
                let now = Utc::now();
                match req {
                    StatusRequest::Status(reply) => {
                        let status = DaemonStatus {
                            uptime_seconds: self.started_at.elapsed().as_secs(),
                            ws_connected: *self.ws_connected_rx.borrow(),
                            entity_count: self.shadow.entity_count(),
                            alias_count: self.shadow.alias_count(),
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
                            entity_count: self.shadow.entity_count(),
                            context_summary: self.shadow.build_context_summary(now),
                            active_clearances: self.clearances.active_notes(now),
                        };
                        let _ = reply.send(ctx);
                    }
                }
            }
        }
    }

    async fn handle_ws_event(&mut self, event: EntitiesEvent, phase: SyncPhase) {
        let now_wall = Utc::now();
        let now_mono = Instant::now();
        if phase == SyncPhase::Initial {
            self.shadow.reset();
        }
        let changes = self.shadow.apply_event(event, Some(now_wall));
        let ctx = self.shadow.household_context();
        if phase == SyncPhase::Initial {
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
            let alerts = self.alerts.clone();
            tokio::task::spawn_blocking(move || {
                for fp in feedback_fps {
                    if let Some(learned) = alerts.apply_learned_baseline(&fp) {
                        info!(fingerprint = %fp, "Learned baseline pattern from feedback");
                        alerts.append_journal_entry(
                            now_wall,
                            &JournalEntry::BaselineLearned {
                                fingerprint: &fp,
                                note: &learned,
                            },
                        );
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
        }
    }
}

impl<T1, T2> EpisodeProcessor<T1, T2>
where
    T1: Tier1Evaluator + 'static,
    T2: Tier2Runner + 'static,
{
    #[must_use]
    pub const fn new(
        config: Arc<MonitorConfig>,
        engine: EngineHandle,
        tier1: Arc<T1>,
        tier2: Arc<T2>,
        alerts: AlertManager,
        tier2_semaphore: Option<Arc<Semaphore>>,
    ) -> Self {
        Self {
            config,
            engine,
            tier1,
            tier2,
            alerts,
            tier2_semaphore,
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
        let active = self.alerts.active_fingerprints(now);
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
                warn!(
                    event_count = events.len(),
                    error = %err,
                    "Tier-1 evaluation failed"
                );
                let _ = self.engine.tx.send(EngineMsg::RecordTier1Error).await;
                let err_str = err.to_string();
                self.alerts.append_journal_entry(
                    now,
                    &JournalEntry::Tier1Error {
                        event_count: events.len(),
                        error: &err_str,
                    },
                );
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
            Tier1Action::LogWatch => {
                let _ = self
                    .engine
                    .tx
                    .send(EngineMsg::RecordWatch {
                        label: t1.label().to_owned(),
                    })
                    .await;
                let event_refs = events
                    .iter()
                    .map(|e| JournalEventRef {
                        entity_id: &e.entity_id,
                        kind: e.kind.as_str(),
                        detail: &e.detail,
                    })
                    .collect();
                self.alerts.append_journal_entry(
                    now,
                    &JournalEntry::Tier1Watch {
                        reason: &t1.reason,
                        note: &t1.note,
                        entities: &t1.entities_of_interest,
                        events: event_refs,
                    },
                );
            }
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
                self.alerts.append_journal_entry(
                    now,
                    &JournalEntry::Tier1Suppressed {
                        reason: &t1.reason,
                        entities,
                        in_flight,
                    },
                );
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
        now: DateTime<Utc>,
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
                self.alerts.append_journal_entry(
                    now,
                    &JournalEntry::Tier2Error {
                        tier1_reason: &t1.reason,
                        error: &err_str,
                    },
                );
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
        let valid_entities = self.engine.record_tier2_verdict(outcome, now).await;

        let notified = match self.alerts.dispatch(&t2, now, Some(&valid_entities)).await {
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
        self.alerts.append_journal_entry(
            now,
            &JournalEntry::Tier2Escalation {
                tier1_reason: &t1.reason,
                proposed_actions: &t2.proposed_actions,
                verdict: VerdictJournal::from_verdict(&t2, saved_transcript.as_deref(), notified),
            },
        );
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
        config.transcripts_dir(),
        None,
        config.max_saved_transcripts,
        &ProcessRunner,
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
    if !config.ha_token_file.is_file() {
        return Err(DaemonError::MissingTokenFile(config.ha_token_file.clone()));
    }
    let token = fs::read_to_string(&config.ha_token_file)?.trim().to_owned();
    if token.is_empty() {
        return Err(DaemonError::EmptyTokenFile(config.ha_token_file.clone()));
    }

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

    let ws_url = config.ha_websocket_url()?;
    let (tier1, tier2, alerts) = build_components(config)?;
    let tier1 = Arc::new(tier1);
    let tier2 = Arc::new(tier2);
    let clearances =
        BenignClearanceTracker::new(config.tier2_benign_cooldown, config.tier2_clearance_ttl, 6)
            .with_store(alerts.store().clone(), Utc::now());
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

    let engine = StateEngine::new(alerts.clone(), ws_connected_rx)
        .with_shadow(ShadowState::with_rules(initial_rules.household))
        .with_filter(TelemetryFilter::with_rules(initial_rules.filter))
        .with_coalescer(coalescer)
        .with_watchdog(watchdog)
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

    // WebSocket loop task.
    let ws_engine = engine_handle.clone();
    let mut ws_stop_rx = stop_rx.clone();
    let ws_task = tokio::spawn(async move {
        let alias_engine = ws_engine.clone();
        let on_aliases = move |aliases: HashMap<String, Vec<String>>| {
            alias_engine.try_send_aliases(aliases);
        };
        let on_event = move |event: EntitiesEvent, phase: SyncPhase| {
            ws_engine.try_send_ws_event(event, phase);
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
        Some(Arc::new(Semaphore::new(2))),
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
                _ = worker_stop_rx.changed() => {
                    if *worker_stop_rx.borrow() {
                        break;
                    }
                    continue;
                }
                received = episode_rx.recv() => received,
            };
            let Some(batch) = item else {
                break;
            };
            processor
                .process_episode(batch, Some(&mut tier2_tasks))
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
) -> Result<(), DaemonError> {
    let now = Utc::now();
    let journal_excerpt = alerts.read_audit_journal_summary(100, DEFAULT_AUDIT_JOURNAL_MAX_BYTES);
    let active = alerts.active_fingerprints(now);
    let verdict = tier2
        .run_deep_audit(&journal_excerpt, &active, live_context)
        .await?;
    let notified = alerts.dispatch(&verdict, now, None).await?;
    let saved_transcript = archive_benign_transcript(config, &verdict).await;
    alerts.append_journal_entry(
        now,
        &JournalEntry::DeepAudit {
            verdict: VerdictJournal::from_verdict(&verdict, saved_transcript.as_deref(), notified),
        },
    );
    info!(
        alert = verdict.alert,
        severity = %verdict.severity,
        fingerprint = %verdict.fingerprint,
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
    let _ = sync_readonly_mcp_config(
        &config.global_mcp_config_file,
        config.workspace_mcp_config_file(),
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
pub async fn run_baseline_review(config: &MonitorConfig, force: bool) -> Result<(), DaemonError> {
    let (_, tier2, alerts) = build_components(config)?;
    let suggested_notes = alerts.read_suggested_notes();
    if suggested_notes.is_empty() {
        info!("No suggested baseline notes to review");
        return Ok(());
    }

    let digest = format!(
        "{:x}",
        Sha256::digest(suggested_notes.join("\n").as_bytes())
    );
    if !force && digest == alerts.last_reviewed_notes_hash() {
        info!("Suggested baseline notes unchanged since last review; skipping");
        return Ok(());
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
        write_atomic(&curator_path, format!("{conv_id}\n").as_bytes(), None)?;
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
    alerts.append_journal_entry(
        Utc::now(),
        &JournalEntry::BaselineReview {
            note_count: count,
            conversation_id: &conv_id,
            notified,
        },
    );
    info!(
        conversation_id = %conv_id,
        note_count = count,
        notified,
        "Baseline review posted"
    );
    Ok(())
}
