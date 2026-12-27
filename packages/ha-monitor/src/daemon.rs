//! Orchestration loop for the two-tier HA anomaly monitor daemon.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{error, info, warn};

use crate::alerts::{
    AlertError, AlertManager, BenignClearanceTracker, DEFAULT_AUDIT_JOURNAL_MAX_BYTES,
    is_never_suppress_domain,
};
use crate::coalescer::EpisodeCoalescer;
use crate::config::{ConfigError, MonitorConfig};
use crate::filter::{SemanticEvent, TelemetryFilter};
use crate::state::{ShadowState, format_local_time};
use crate::tier1::{Tier1Action, Tier1Error, Tier1Evaluator, Tier1Verdict, Tier1Watcher};
use crate::tier2::{
    Tier2Error, Tier2Investigator, Tier2Runner, Tier2Verdict, archive_and_clean_conversation,
    sync_readonly_mcp_config,
};
use crate::watchdog::SyntheticWatchdog;
use crate::ws_client::run_websocket_loop;
use crate::{entity_object_id, lock_unpoisoned, now_unix_secs, truncate_chars};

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
}

/// Shared mutable runtime state accessed briefly without holding locks across `.await`.
pub struct SharedEpisodeState {
    pub shadow: ShadowState,
    pub clearances: BenignClearanceTracker,
    pub recent_episodes: VecDeque<String>,
    pub in_flight_entities: HashMap<String, usize>,
    pub recent_cap: usize,
}

impl SharedEpisodeState {
    #[must_use]
    pub fn new(shadow: ShadowState, clearances: BenignClearanceTracker, recent_cap: usize) -> Self {
        Self {
            shadow,
            clearances,
            recent_episodes: VecDeque::with_capacity(recent_cap),
            in_flight_entities: HashMap::new(),
            recent_cap,
        }
    }

    pub fn push_recent(&mut self, entry: String) {
        if self.recent_cap == 0 {
            return;
        }
        while self.recent_episodes.len() >= self.recent_cap {
            self.recent_episodes.pop_front();
        }
        self.recent_episodes.push_back(entry);
    }
}

struct InFlightGuard {
    shared: Arc<Mutex<SharedEpisodeState>>,
    tracked: Vec<String>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = lock_unpoisoned(&self.shared);
        for eid in &self.tracked {
            if let Some(count) = guard.in_flight_entities.get_mut(eid) {
                if *count <= 1 {
                    guard.in_flight_entities.remove(eid);
                } else {
                    *count -= 1;
                }
            }
        }
        drop(guard);
    }
}

fn build_components(
    config: &MonitorConfig,
) -> Result<(Tier1Watcher, Tier2Investigator, AlertManager), DaemonError> {
    let tier1 = Tier1Watcher::new(
        &config.llama_url,
        config.baseline_file(),
        config.tier1_timeout_seconds,
    )?;
    let tier2 = Tier2Investigator::from_config(config);
    let alerts = AlertManager::new(
        config.state_file(),
        config.journal_file(),
        config.suggested_notes_file(),
        config.notify_webhook_url_file.clone(),
        Some(config.baseline_file()),
        config.alert_cooldown_seconds,
        config.journal_max_bytes,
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
    let agy_bin = config.agy_bin.clone();
    let cid = verdict.conversation_id.clone();
    let fp = verdict.fingerprint.clone();
    let dir = config.transcripts_dir();
    let max_files = config.max_saved_transcripts;
    tokio::task::spawn_blocking(move || {
        archive_and_clean_conversation(&agy_bin, &cid, &fp, &dir, None, max_files, None)
    })
    .await
    .ok()
    .flatten()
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

/// Process a single flushed episode: run Tier-1 triage, apply suppression rules, and spawn Tier-2
/// escalations without blocking subsequent episodes.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn process_episode<T1, T2>(
    config: &MonitorConfig,
    events: Vec<SemanticEvent>,
    context_summary: String,
    shared: &Arc<Mutex<SharedEpisodeState>>,
    tier1: &T1,
    tier2: &Arc<T2>,
    alerts: &Arc<AlertManager>,
    now: f64,
    tier2_semaphore: Option<&Arc<Semaphore>>,
    tier2_tasks: &mut Option<&mut JoinSet<()>>,
) where
    T1: Tier1Evaluator,
    T2: Tier2Runner + 'static,
{
    if events.is_empty() {
        return;
    }
    let active = alerts.active_fingerprints(now);
    let (recent_list, cleared_notes) = {
        let mut guard = lock_unpoisoned(shared);
        let recent: Vec<String> = guard.recent_episodes.iter().cloned().collect();
        let cleared = guard.clearances.active_notes(now);
        drop(guard);
        (recent, cleared)
    };

    let t1 = match tier1
        .evaluate(
            &events,
            &context_summary,
            &recent_list,
            &active,
            &cleared_notes,
        )
        .await
    {
        Ok(verdict) => verdict,
        Err(err) => {
            warn!("Tier-1 evaluation failed ({} events): {err}", events.len());
            alerts.append_journal(&json!({
                "ts": now,
                "source": "tier1_error",
                "event_count": events.len(),
                "error": err.to_string(),
            }));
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
        lock_unpoisoned(shared).push_recent(summary);
        return;
    }

    if t1.action == Tier1Action::Escalate {
        let suppressed = lock_unpoisoned(shared).clearances.is_suppressed(
            &events,
            &t1.entities_of_interest,
            now,
        );
        if suppressed {
            let sorted_entities = unique_sorted_entities(&events);
            info!(
                "Suppressing repeat Tier-1 escalation covered by recent Tier-2 benign clearance (entities={})",
                sorted_entities.join(",")
            );
            lock_unpoisoned(shared).push_recent(format!("[suppressed_benign] {}", t1.label()));
            alerts.append_journal(&json!({
                "ts": now,
                "source": "tier1_suppressed",
                "reason": t1.reason,
                "entities": sorted_entities,
            }));
            return;
        }
    }

    if t1.action == Tier1Action::LogWatch {
        lock_unpoisoned(shared).push_recent(format!("[log_watch] {}", t1.label()));
        let serialized_events: Vec<Value> = events
            .iter()
            .map(|e| {
                json!({
                    "entity_id": e.entity_id,
                    "kind": e.kind.as_str(),
                    "detail": e.detail,
                })
            })
            .collect();
        alerts.append_journal(&json!({
            "ts": now,
            "source": "tier1_watch",
            "reason": t1.reason,
            "note": t1.note,
            "entities": t1.entities_of_interest,
            "events": serialized_events,
        }));
        return;
    }

    let event_entities = unique_sorted_entities(&events);
    let can_dedup = !events.iter().any(|ev| ev.urgent)
        && !event_entities.is_empty()
        && !event_entities
            .iter()
            .any(|eid| is_never_suppress_domain(eid));

    {
        let mut guard = lock_unpoisoned(shared);
        if can_dedup
            && event_entities
                .iter()
                .all(|eid| guard.in_flight_entities.get(eid).copied().unwrap_or(0) > 0)
        {
            guard.push_recent(format!("[suppressed_inflight] {}", t1.label()));
            drop(guard);
            info!(
                "Suppressing duplicate Tier-1 escalation while Tier-2 investigation is already in flight (entities={})",
                event_entities.join(",")
            );
            alerts.append_journal(&json!({
                "ts": now,
                "source": "tier1_suppressed",
                "reason": t1.reason,
                "entities": event_entities,
                "in_flight": true,
            }));
            return;
        }
        for eid in &event_entities {
            *guard.in_flight_entities.entry(eid.clone()).or_insert(0) += 1;
        }
    }

    let guard = InFlightGuard {
        shared: Arc::clone(shared),
        tracked: event_entities,
    };
    let fut = run_tier2_escalation(
        config.clone(),
        events,
        context_summary,
        t1,
        recent_list,
        Arc::clone(shared),
        Arc::clone(tier2),
        Arc::clone(alerts),
        now,
        tier2_semaphore.map(Arc::clone),
        guard,
    );
    if let Some(tasks) = tier2_tasks.as_deref_mut() {
        tasks.spawn(fut);
    } else {
        fut.await;
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_tier2_escalation<T2: Tier2Runner + 'static>(
    config: MonitorConfig,
    events: Vec<SemanticEvent>,
    context_summary: String,
    t1: Tier1Verdict,
    recent_list: Vec<String>,
    shared: Arc<Mutex<SharedEpisodeState>>,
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

    let events_for_t2 = events.clone();
    let context_for_t2 = context_summary.clone();
    let t1_for_t2 = t1.clone();
    let recent_for_t2 = recent_list.clone();
    let t2_result = tokio::task::spawn_blocking(move || {
        tier2.investigate_escalation(&events_for_t2, &context_for_t2, &t1_for_t2, &recent_for_t2)
    })
    .await;
    drop(permit);

    let t2 = match t2_result {
        Ok(Ok(verdict)) => verdict,
        Ok(Err(err)) => {
            error!("Tier-2 investigation failed: {err}");
            lock_unpoisoned(&shared).push_recent(format!("[tier2_error] {}", t1.label()));
            alerts.append_journal(&json!({
                "ts": now,
                "source": "tier2_error",
                "tier1_reason": t1.reason,
                "error": err.to_string(),
            }));
            return;
        }
        Err(join_err) => {
            error!("Tier-2 task panicked: {join_err}");
            return;
        }
    };

    let valid_entities: HashSet<String> = {
        let mut guard = lock_unpoisoned(&shared);
        let valid: HashSet<String> = guard.shadow.entities.keys().cloned().collect();
        if t2.alert {
            guard.push_recent(format!("[alert:{}] {}", t2.severity, t2.title));
        } else {
            let mut cleared: HashSet<String> = events.iter().map(|e| e.entity_id.clone()).collect();
            for eid in &t1.entities_of_interest {
                if valid.contains(eid) {
                    cleared.insert(eid.clone());
                }
            }
            let clearance_note = if !t2.suggested_baseline_note.is_empty() {
                t2.suggested_baseline_note.clone()
            } else if !t2.title.is_empty() {
                t2.title.clone()
            } else {
                truncate_chars(&t2.message, 160).to_owned()
            };
            guard
                .clearances
                .record(cleared, &clearance_note, now_unix_secs());
            let label = if t2.title.is_empty() {
                clearance_note
            } else {
                t2.title.clone()
            };
            guard.push_recent(format!("[cleared_benign] {label}"));
        }
        drop(guard);
        valid
    };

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
    alerts.append_journal(&json!({
        "ts": now,
        "source": "tier2_escalation",
        "tier1_reason": t1.reason,
        "alert": t2.alert,
        "severity": t2.severity,
        "fingerprint": t2.fingerprint,
        "title": t2.title,
        "message": t2.message,
        "evidence": t2.evidence,
        "proposed_actions": t2.proposed_actions,
        "conversation_id": t2.conversation_id,
        "saved_transcript": saved_transcript,
        "notified": notified,
        "suggested_baseline_note": t2.suggested_baseline_note,
    }));
}

/// Run the live Home Assistant WebSocket monitoring daemon until `SIGINT` or `SIGTERM`.
///
/// # Errors
///
/// Returns [`DaemonError`] if configuration, token file loading, or HTTP client setup fails.
#[allow(clippy::too_many_lines)]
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
        config.tier2_benign_cooldown_seconds,
        config.tier2_clearance_ttl_seconds,
        6,
    );
    let shared = Arc::new(Mutex::new(SharedEpisodeState::new(
        ShadowState::new(),
        clearances,
        5,
    )));
    let filter_state = Arc::new(Mutex::new(TelemetryFilter::new()));
    let coalescer = Arc::new(Mutex::new(EpisodeCoalescer::new(
        config.episode_quiet_seconds,
        config.episode_max_seconds,
        config.urgent_flush_seconds,
    )));
    let (stop_tx, stop_rx) = watch::channel(false);
    let (episode_tx, mut episode_rx) =
        mpsc::unbounded_channel::<(Vec<SemanticEvent>, String, f64)>();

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

    // WebSocket loop task.
    let ws_shared = Arc::clone(&shared);
    let ws_filter = Arc::clone(&filter_state);
    let ws_coalescer = Arc::clone(&coalescer);
    let ws_alerts = Arc::clone(&alerts);
    let mut ws_stop_rx = stop_rx.clone();
    let ws_task = tokio::spawn(async move {
        let alias_shared = Arc::clone(&ws_shared);
        let on_aliases = move |aliases: HashMap<String, Vec<String>>| {
            let count = aliases.len();
            lock_unpoisoned(&alias_shared).shadow.set_aliases(aliases);
            info!("Loaded entity registry aliases for {count} entities");
        };
        let on_event = move |event: Value, is_initial: bool| {
            let now = now_unix_secs();
            let mut feedback_fps = Vec::new();
            let mut emitted = Vec::new();
            {
                let mut state_guard = lock_unpoisoned(&ws_shared);
                if is_initial {
                    state_guard.shadow.reset();
                }
                let changes = state_guard.shadow.apply_event(&event, Some(now));
                let ctx = state_guard.shadow.household_context();
                let mut filter_guard = lock_unpoisoned(&ws_filter);
                if is_initial {
                    for ch in &changes {
                        let _ = filter_guard
                            .process(ch, &ctx, |id| state_guard.shadow.entities.contains_key(id));
                    }
                    let entity_count = state_guard.shadow.entities.len();
                    drop(filter_guard);
                    drop(state_guard);
                    info!("Initial entity sync complete ({entity_count} entities)");
                    return;
                }
                for ch in &changes {
                    if ch.entity_id == "input_text.ha_monitor_feedback"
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
                    if let Some(semantic) = filter_guard
                        .process(ch, &ctx, |id| state_guard.shadow.entities.contains_key(id))
                    {
                        emitted.push(semantic);
                    }
                }
            }
            for fp in feedback_fps {
                if let Some(learned) = ws_alerts.apply_learned_baseline(&fp) {
                    info!("Learned baseline pattern for fingerprint={fp} from feedback");
                    ws_alerts.append_journal(&json!({
                        "ts": now,
                        "source": "baseline_learned",
                        "fingerprint": fp,
                        "note": learned,
                    }));
                }
            }
            if !emitted.is_empty() {
                let mut c_guard = lock_unpoisoned(&ws_coalescer);
                for ev in emitted {
                    c_guard.add(ev, now);
                }
            }
        };
        run_websocket_loop(
            &ws_url,
            &token,
            on_event,
            &mut ws_stop_rx,
            Some(on_aliases),
            2.0,
            60.0,
        )
        .await;
    });

    // Scheduler task running watchdog scans and flushing episodes.
    let sched_shared = Arc::clone(&shared);
    let sched_coalescer = Arc::clone(&coalescer);
    let mut sched_stop_rx = stop_rx.clone();
    let watchdog_interval = config.watchdog_interval_seconds;
    let sched_task = tokio::spawn(async move {
        let mut watchdog = SyntheticWatchdog::new();
        let mut last_watchdog = now_unix_secs();
        while !*sched_stop_rx.borrow() {
            let now = now_unix_secs();
            let flushed = {
                let synth = if now - last_watchdog >= watchdog_interval {
                    last_watchdog = now;
                    watchdog.scan(&lock_unpoisoned(&sched_shared).shadow, now)
                } else {
                    Vec::new()
                };
                let mut c_guard = lock_unpoisoned(&sched_coalescer);
                for ev in synth {
                    c_guard.add(ev, now);
                }
                if c_guard.should_flush(now) {
                    c_guard.flush(now)
                } else {
                    Vec::new()
                }
            };
            if !flushed.is_empty() {
                let snap = lock_unpoisoned(&sched_shared)
                    .shadow
                    .build_context_summary(now);
                let _ = episode_tx.send((flushed, snap, now));
            }
            tokio::select! {
                _ = sched_stop_rx.changed() => break,
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    });

    // Worker task draining flushed episodes.
    let worker_config = config.clone();
    let worker_shared = Arc::clone(&shared);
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
            let Some((episode, context_summary, flush_now)) = item else {
                break;
            };
            let mut set_ref = Some(&mut tier2_tasks);
            process_episode(
                &worker_config,
                episode,
                context_summary,
                &worker_shared,
                &tier1,
                &worker_tier2,
                &worker_alerts,
                flush_now,
                Some(&sem),
                &mut set_ref,
            )
            .await;
        }
        tier2_tasks.abort_all();
        while tier2_tasks.join_next().await.is_some() {}
    });

    let _ = tokio::join!(ws_task, sched_task, worker_task);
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
) -> Result<i32, DaemonError> {
    let now = now_unix_secs();
    let journal_excerpt = alerts.read_audit_journal_summary(100, DEFAULT_AUDIT_JOURNAL_MAX_BYTES);
    let active = alerts.active_fingerprints(now);
    let verdict = tier2.run_deep_audit(&journal_excerpt, &active)?;
    let notified = alerts.dispatch(&verdict, now, None).await?;
    let saved_transcript = archive_benign_transcript(config, &verdict).await;
    alerts.append_journal(&json!({
        "ts": now,
        "source": "deep_audit",
        "alert": verdict.alert,
        "severity": verdict.severity,
        "fingerprint": verdict.fingerprint,
        "title": verdict.title,
        "message": verdict.message,
        "evidence": verdict.evidence,
        "conversation_id": verdict.conversation_id,
        "saved_transcript": saved_transcript,
        "notified": notified,
        "suggested_baseline_note": verdict.suggested_baseline_note,
    }));
    info!(
        "Deep audit complete: alert={} severity={} fingerprint={} notified={notified}",
        verdict.alert, verdict.severity, verdict.fingerprint
    );
    Ok(0)
}

/// Execute a scheduled deep audit.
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
    run_audit_with(config, &tier2, &alerts).await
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
    let (conv_id, _) = tier2.run_baseline_review(
        &baseline_text,
        &suggested_notes,
        (!curator_id.is_empty()).then_some(curator_id.as_str()),
        &config.curator_model,
    )?;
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
    alerts.append_journal(&json!({
        "ts": now_unix_secs(),
        "source": "baseline_review",
        "note_count": count,
        "conversation_id": conv_id,
        "notified": notified,
    }));
    info!("Baseline review posted to conversation={conv_id} ({count} {noun}, notified={notified})");
    Ok(0)
}
