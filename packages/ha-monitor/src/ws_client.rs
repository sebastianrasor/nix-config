//! Home Assistant outbound WebSocket client using `subscribe_entities`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tracing::{info, warn};
use url::Url;

use crate::state::EntitiesEvent;
use crate::truncate_chars;

pub const ENTITY_REGISTRY_BATCH_SIZE: usize = 250;
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub const DEFAULT_PONG_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(15);
pub const HEALTHY_SESSION_THRESHOLD: Duration = Duration::from_secs(60);

/// Distinguishes the initial `subscribe_entities` snapshot from subsequent live diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyncPhase {
    Initial,
    Live,
}

/// Reconnection and batching parameters for [`run_websocket_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WsLoopConfig {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub batch_size: usize,
}

impl Default for WsLoopConfig {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
            batch_size: ENTITY_REGISTRY_BATCH_SIZE,
        }
    }
}

/// Errors raised while connecting to or driving a Home Assistant WebSocket session.
#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("Unexpected greeting: {0}")]
    UnexpectedGreeting(String),
    #[error("WebSocket auth failed: {0}")]
    AuthFailed(String),
    #[error("subscribe_entities failed: {0}")]
    SubscribeFailed(String),
    #[error("Invalid JSON frame: {0}")]
    Json(#[from] serde_json::Error),
    #[error("WebSocket transport error: {0}")]
    Transport(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("WebSocket frame error: {0}")]
    Frame(String),
    #[error("WebSocket timed out: {0}")]
    Timeout(String),
    #[error("WebSocket connection closed unexpectedly")]
    Closed,
}

/// Incoming frame abstraction used by [`drive_ws_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFrame {
    Text(String),
    Closed,
    Error(String),
}

/// Outbound Home Assistant WebSocket command payload.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub enum WsCommand<'a> {
    #[serde(rename = "auth")]
    Auth { access_token: &'a str },
    #[serde(rename = "subscribe_entities")]
    SubscribeEntities { id: u64 },
    #[serde(rename = "subscribe_events")]
    SubscribeEvents { id: u64, event_type: &'a str },
    #[serde(rename = "config/entity_registry/list")]
    EntityRegistryList { id: u64 },
    #[serde(rename = "config/entity_registry/get_entries")]
    EntityRegistryGetEntries { id: u64, entity_ids: &'a [String] },
}

impl fmt::Debug for WsCommand<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth { .. } => f
                .debug_struct("Auth")
                .field("access_token", &"<redacted>")
                .finish(),
            Self::SubscribeEntities { id } => {
                f.debug_struct("SubscribeEntities").field("id", id).finish()
            }
            Self::SubscribeEvents { id, event_type } => f
                .debug_struct("SubscribeEvents")
                .field("id", id)
                .field("event_type", event_type)
                .finish(),
            Self::EntityRegistryList { id } => f
                .debug_struct("EntityRegistryList")
                .field("id", id)
                .finish(),
            Self::EntityRegistryGetEntries { id, entity_ids } => f
                .debug_struct("EntityRegistryGetEntries")
                .field("id", id)
                .field("entity_ids", entity_ids)
                .finish(),
        }
    }
}

/// Minimal async WebSocket session interface enabling deterministic unit tests.
pub trait WsSession: Send {
    fn send_command(
        &mut self,
        command: &WsCommand<'_>,
    ) -> impl Future<Output = Result<(), WsError>> + Send;
    fn recv_frame(&mut self) -> impl Future<Output = Result<Option<WsFrame>, WsError>> + Send;
}

fn deserialize_lossy_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

#[derive(Debug, Default, Deserialize)]
struct WsIncoming {
    #[serde(rename = "type", default)]
    msg_type: Option<String>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy_bool")]
    success: bool,
    #[serde(default)]
    event: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
}

fn is_entries_result(msg: &WsIncoming) -> Option<&Value> {
    msg.success
        .then_some(msg.result.as_ref())
        .flatten()
        .filter(|v| v.is_object() || v.is_array())
}

fn clean_aliases(raw: Option<&Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    raw.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && seen.insert(*s))
        .map(str::to_owned)
        .collect()
}

/// Extract ordered, unique `entity_id`s for non-disabled registry entries.
#[must_use]
pub fn extract_active_entity_ids(registry_entries: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    registry_entries
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|obj| obj.get("disabled_by").is_none_or(Value::is_null))
        .filter_map(|obj| obj.get("entity_id").and_then(Value::as_str))
        .filter(|eid| !eid.is_empty() && seen.insert(*eid))
        .map(str::to_owned)
        .collect()
}

/// Extract ordered, deduplicated non-empty voice aliases per `entity_id`.
#[must_use]
pub fn extract_entity_aliases(registry_entries: &Value) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    let mut insert_entry = |fallback_key: Option<&str>, entry: &Value| {
        let Some(obj) = entry.as_object() else {
            return;
        };
        let Some(eid) = obj
            .get("entity_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| fallback_key.filter(|s| !s.is_empty()))
        else {
            return;
        };
        let cleaned = clean_aliases(obj.get("aliases"));
        if !cleaned.is_empty() {
            out.insert(eid.to_owned(), cleaned);
        }
    };
    match registry_entries {
        Value::Object(map) => {
            for (key, entry) in map {
                insert_entry(Some(key), entry);
            }
        }
        Value::Array(list) => {
            for entry in list {
                insert_entry(None, entry);
            }
        }
        _ => {}
    }
    out
}

#[must_use]
pub fn should_refresh_aliases(event: &Value) -> bool {
    let Some(data) = event.get("data").and_then(Value::as_object) else {
        return false;
    };
    match data.get("action").and_then(Value::as_str) {
        Some("create" | "remove") => true,
        Some("update") => {
            data.get("old_entity_id").is_some_and(|v| !v.is_null())
                || data
                    .get("changes")
                    .and_then(Value::as_object)
                    .is_some_and(|c| {
                        c.contains_key("aliases")
                            || c.contains_key("entity_id")
                            || c.contains_key("disabled_by")
                    })
        }
        _ => false,
    }
}

fn effective_batch_size(batch_size: usize) -> usize {
    if batch_size == 0 {
        warn!(
            default = ENTITY_REGISTRY_BATCH_SIZE,
            "Entity registry batch_size was 0; falling back to default"
        );
        ENTITY_REGISTRY_BATCH_SIZE
    } else {
        batch_size
    }
}

/// Return `true` if a subscribed session stayed healthy long enough to reset reconnect backoff.
#[must_use]
pub const fn should_reset_backoff(uptime: Duration, threshold: Duration) -> bool {
    uptime.as_nanos() >= threshold.as_nanos()
}

fn chunk_entity_ids(entity_ids: &[String], batch_size: usize) -> VecDeque<Vec<String>> {
    if entity_ids.is_empty() {
        return VecDeque::new();
    }
    entity_ids
        .chunks(batch_size.max(1))
        .map(<[String]>::to_vec)
        .collect()
}

struct FrameContext<'a, FE, FA> {
    entities_sub_id: u64,
    phase: SyncPhase,
    batch_size: usize,
    on_event: &'a mut FE,
    on_aliases: Option<&'a mut FA>,
}

struct SessionState {
    next_id: u64,
    registry_sub_id: Option<u64>,
    pending_list_req_id: Option<u64>,
    pending_batch_req_id: Option<u64>,
    pending_remaining_chunks: VecDeque<Vec<String>>,
    pending_aliases_acc: HashMap<String, Vec<String>>,
    registry_refresh_queued: bool,
    has_alias_cb: bool,
}

impl SessionState {
    fn new(has_alias_cb: bool) -> Self {
        Self {
            next_id: 1,
            registry_sub_id: None,
            pending_list_req_id: None,
            pending_batch_req_id: None,
            pending_remaining_chunks: VecDeque::new(),
            pending_aliases_acc: HashMap::new(),
            registry_refresh_queued: false,
            has_alias_cb,
        }
    }

    const fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    const fn refresh_in_flight(&self) -> bool {
        self.pending_list_req_id.is_some() || self.pending_batch_req_id.is_some()
    }

    fn begin_alias_batches(
        list_result: &Value,
        batch_size: usize,
    ) -> (HashMap<String, Vec<String>>, VecDeque<Vec<String>>) {
        let active_ids = extract_active_entity_ids(list_result);
        let aliases = extract_entity_aliases(list_result);
        let chunks = chunk_entity_ids(&active_ids, batch_size);
        (aliases, chunks)
    }

    async fn await_result<W: WsSession>(
        &mut self,
        ws: &mut W,
        expected_id: u64,
    ) -> Result<(WsIncoming, String), WsError> {
        loop {
            let (msg, raw) = recv_json_frame(ws).await?;
            match (msg.msg_type.as_deref(), msg.id) {
                (Some("result"), Some(id)) if id == expected_id => return Ok((msg, raw)),
                (Some("event"), id)
                    if self.registry_sub_id.is_some()
                        && id == self.registry_sub_id
                        && msg.event.as_ref().is_some_and(should_refresh_aliases) =>
                {
                    self.registry_refresh_queued = true;
                }
                _ => {}
            }
        }
    }

    async fn request_registry_refresh<W: WsSession>(&mut self, ws: &mut W) -> Result<(), WsError> {
        if !self.has_alias_cb {
            return Ok(());
        }
        if self.refresh_in_flight() {
            self.registry_refresh_queued = true;
            return Ok(());
        }
        let req_id = self.alloc_id();
        self.pending_list_req_id = Some(req_id);
        ws.send_command(&WsCommand::EntityRegistryList { id: req_id })
            .await
    }

    async fn maybe_flush_refresh_queue<W: WsSession>(&mut self, ws: &mut W) -> Result<(), WsError> {
        if self.registry_refresh_queued {
            self.registry_refresh_queued = false;
            self.request_registry_refresh(ws).await?;
        }
        Ok(())
    }

    async fn send_next_batch_or_finish<W, FA, AFut>(
        &mut self,
        ws: &mut W,
        on_aliases: Option<&mut FA>,
    ) -> Result<bool, WsError>
    where
        W: WsSession,
        FA: FnMut(HashMap<String, Vec<String>>) -> AFut + Send,
        AFut: Future<Output = bool> + Send,
    {
        if let Some(chunk) = self.pending_remaining_chunks.pop_front() {
            let req_id = self.alloc_id();
            self.pending_batch_req_id = Some(req_id);
            ws.send_command(&WsCommand::EntityRegistryGetEntries {
                id: req_id,
                entity_ids: &chunk,
            })
            .await?;
            return Ok(true);
        }
        let completed = std::mem::take(&mut self.pending_aliases_acc);
        if let Some(cb) = on_aliases
            && !cb(completed).await
        {
            return Ok(false);
        }
        self.maybe_flush_refresh_queue(ws).await?;
        Ok(true)
    }

    async fn handle_text_frame<W, FE, EFut, FA, AFut>(
        &mut self,
        ws: &mut W,
        text: &str,
        ctx: &mut FrameContext<'_, FE, FA>,
    ) -> Result<bool, WsError>
    where
        W: WsSession,
        FE: FnMut(EntitiesEvent, SyncPhase) -> EFut + Send,
        EFut: Future<Output = bool> + Send,
        FA: FnMut(HashMap<String, Vec<String>>) -> AFut + Send,
        AFut: Future<Output = bool> + Send,
    {
        let msg: WsIncoming = match serde_json::from_str(text) {
            Ok(parsed) => parsed,
            Err(err) => {
                warn!(
                    error = %err,
                    frame = %truncate_chars(text, 400),
                    "Ignoring malformed incoming WebSocket JSON frame"
                );
                return Ok(true);
            }
        };
        match (msg.msg_type.as_deref(), msg.id) {
            (Some("event"), Some(id)) if id == ctx.entities_sub_id => {
                if let Some(ev_val) = msg.event.filter(Value::is_object) {
                    let phase = ctx.phase;
                    ctx.phase = SyncPhase::Live;
                    match serde_json::from_value::<EntitiesEvent>(ev_val) {
                        Ok(ev) => {
                            if !(ctx.on_event)(ev, phase).await {
                                return Ok(false);
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "Ignoring malformed subscribe_entities event");
                        }
                    }
                }
            }
            (Some("event"), id)
                if self.registry_sub_id.is_some()
                    && id == self.registry_sub_id
                    && msg.event.as_ref().is_some_and(should_refresh_aliases) =>
            {
                self.request_registry_refresh(ws).await?;
            }
            (Some("result"), id)
                if self.pending_list_req_id.is_some() && id == self.pending_list_req_id =>
            {
                self.pending_list_req_id = None;
                if msg.success
                    && let Some(res) = msg.result.as_ref().filter(|v| v.is_array())
                {
                    let (aliases, chunks) = Self::begin_alias_batches(res, ctx.batch_size);
                    self.pending_aliases_acc = aliases;
                    self.pending_remaining_chunks = chunks;
                    if !self
                        .send_next_batch_or_finish(ws, ctx.on_aliases.as_deref_mut())
                        .await?
                    {
                        return Ok(false);
                    }
                } else {
                    warn!(
                        response = %truncate_chars(text, 400),
                        "config/entity_registry/list refresh failed"
                    );
                    self.maybe_flush_refresh_queue(ws).await?;
                }
            }
            (Some("result"), id)
                if self.pending_batch_req_id.is_some() && id == self.pending_batch_req_id =>
            {
                self.pending_batch_req_id = None;
                if let Some(res) = is_entries_result(&msg) {
                    self.pending_aliases_acc.extend(extract_entity_aliases(res));
                    if !self
                        .send_next_batch_or_finish(ws, ctx.on_aliases.as_deref_mut())
                        .await?
                    {
                        return Ok(false);
                    }
                } else {
                    warn!(
                        response = %truncate_chars(text, 400),
                        "config/entity_registry/get_entries refresh failed"
                    );
                    self.pending_remaining_chunks.clear();
                    self.pending_aliases_acc.clear();
                    self.maybe_flush_refresh_queue(ws).await?;
                }
            }
            _ => {}
        }
        Ok(true)
    }
}

/// Authenticate, sync/watch entity registry aliases, and stream `subscribe_entities` diffs with
/// synchronous callbacks.
///
/// # Errors
///
/// Returns [`WsError`] if authentication, initial subscription, or transport fails.
pub async fn drive_ws_session<W, FE, FA>(
    ws: &mut W,
    token: &str,
    mut on_event: FE,
    stop_rx: &mut watch::Receiver<bool>,
    on_aliases: Option<&mut FA>,
    batch_size: usize,
) -> Result<(), WsError>
where
    W: WsSession,
    FE: FnMut(EntitiesEvent, SyncPhase) + Send,
    FA: FnMut(HashMap<String, Vec<String>>) + Send,
{
    let mut async_aliases = on_aliases.map(|cb| {
        move |aliases: HashMap<String, Vec<String>>| {
            cb(aliases);
            std::future::ready(true)
        }
    });
    let mut subscribed_at = None;
    drive_ws_session_async(
        ws,
        token,
        move |ev, phase| {
            on_event(ev, phase);
            std::future::ready(true)
        },
        stop_rx,
        async_aliases.as_mut(),
        batch_size,
        None,
        &mut subscribed_at,
    )
    .await
}

/// Authenticate, sync/watch aliases, and stream diffs with async backpressured callbacks and
/// delayed `connected_tx` signaling after `subscribe_entities` succeeds.
///
/// # Errors
///
/// Returns [`WsError`] if authentication, initial subscription, or transport fails.
#[expect(
    clippy::too_many_arguments,
    reason = "internal async WebSocket driver exposing status and stop signals for tests"
)]
pub async fn drive_ws_session_async<W, FE, EFut, FA, AFut>(
    ws: &mut W,
    token: &str,
    mut on_event: FE,
    stop_rx: &mut watch::Receiver<bool>,
    mut on_aliases: Option<&mut FA>,
    batch_size: usize,
    connected_tx: Option<&watch::Sender<bool>>,
    subscribed_at: &mut Option<Instant>,
) -> Result<(), WsError>
where
    W: WsSession,
    FE: FnMut(EntitiesEvent, SyncPhase) -> EFut + Send,
    EFut: Future<Output = bool> + Send,
    FA: FnMut(HashMap<String, Vec<String>>) -> AFut + Send,
    AFut: Future<Output = bool> + Send,
{
    if *stop_rx.borrow() {
        return Ok(());
    }
    let batch_size = effective_batch_size(batch_size);
    let mut state = SessionState::new(on_aliases.is_some());
    let handshake_deadline = Instant::now() + DEFAULT_HANDSHAKE_TIMEOUT;
    let entities_sub_id = {
        let handshake = async {
            let (auth_prompt, prompt_raw) = recv_json_frame(ws).await?;
            if auth_prompt.msg_type.as_deref() != Some("auth_required") {
                return Err(WsError::UnexpectedGreeting(prompt_raw));
            }

            ws.send_command(&WsCommand::Auth {
                access_token: token,
            })
            .await?;
            let (auth_reply, auth_raw) = recv_json_frame(ws).await?;
            if auth_reply.msg_type.as_deref() != Some("auth_ok") {
                return Err(WsError::AuthFailed(auth_raw));
            }

            if !sync_initial_aliases(&mut state, ws, on_aliases.as_deref_mut(), batch_size).await? {
                return Ok(None);
            }

            let entities_sub_id = state.alloc_id();
            ws.send_command(&WsCommand::SubscribeEntities {
                id: entities_sub_id,
            })
            .await?;
            let (sub_reply, sub_raw) = state.await_result(ws, entities_sub_id).await?;
            if !sub_reply.success {
                return Err(WsError::SubscribeFailed(sub_raw));
            }
            state.maybe_flush_refresh_queue(ws).await?;
            Ok(Some(entities_sub_id))
        };
        tokio::pin!(handshake);
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        return Ok(());
                    }
                }
                () = tokio::time::sleep_until(handshake_deadline) => {
                    return Err(WsError::Timeout("initial auth/subscribe handshake".to_owned()));
                }
                res = &mut handshake => {
                    match res? {
                        Some(id) => break id,
                        None => return Ok(()),
                    }
                }
            }
        }
    };

    *subscribed_at = Some(Instant::now());
    if let Some(tx) = connected_tx {
        let _ = tx.send(true);
    }

    let mut ctx = FrameContext {
        entities_sub_id,
        phase: SyncPhase::Initial,
        batch_size,
        on_event: &mut on_event,
        on_aliases,
    };
    while !*stop_rx.borrow() {
        let frame_opt = tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
                continue;
            }
            res = ws.recv_frame() => res?,
        };
        let Some(frame) = frame_opt else {
            break;
        };
        match frame {
            WsFrame::Text(text) => {
                if !state.handle_text_frame(ws, &text, &mut ctx).await? {
                    break;
                }
            }
            WsFrame::Closed => {
                warn!("WebSocket closed");
                break;
            }
            WsFrame::Error(err) => {
                warn!(error = %err, "WebSocket frame error");
                return Err(WsError::Frame(err));
            }
        }
    }
    Ok(())
}

async fn sync_initial_aliases<W, FA, AFut>(
    state: &mut SessionState,
    ws: &mut W,
    on_aliases: Option<&mut FA>,
    batch_size: usize,
) -> Result<bool, WsError>
where
    W: WsSession,
    FA: FnMut(HashMap<String, Vec<String>>) -> AFut + Send,
    AFut: Future<Output = bool> + Send,
{
    if !state.has_alias_cb {
        return Ok(true);
    }
    let list_id = state.alloc_id();
    ws.send_command(&WsCommand::EntityRegistryList { id: list_id })
        .await?;
    let (list_reply, list_raw) = state.await_result(ws, list_id).await?;
    if list_reply.success
        && let Some(result) = list_reply.result.as_ref().filter(|v| v.is_array())
    {
        let (mut aliases, chunks) = SessionState::begin_alias_batches(result, batch_size);
        let mut batches_ok = true;
        for chunk in chunks {
            let batch_id = state.alloc_id();
            ws.send_command(&WsCommand::EntityRegistryGetEntries {
                id: batch_id,
                entity_ids: &chunk,
            })
            .await?;
            let (batch_reply, batch_raw) = state.await_result(ws, batch_id).await?;
            if let Some(res) = is_entries_result(&batch_reply) {
                aliases.extend(extract_entity_aliases(res));
            } else {
                warn!(
                    response = %truncate_chars(&batch_raw, 400),
                    "config/entity_registry/get_entries failed"
                );
                batches_ok = false;
                break;
            }
        }
        if batches_ok
            && let Some(cb) = on_aliases
            && !cb(aliases).await
        {
            return Ok(false);
        }
    } else {
        warn!(
            response = %truncate_chars(&list_raw, 400),
            "config/entity_registry/list failed"
        );
    }

    let reg_sub_id = state.alloc_id();
    state.registry_sub_id = Some(reg_sub_id);
    ws.send_command(&WsCommand::SubscribeEvents {
        id: reg_sub_id,
        event_type: "entity_registry_updated",
    })
    .await?;
    let (reg_reply, reg_raw) = state.await_result(ws, reg_sub_id).await?;
    if !reg_reply.success {
        warn!(
            response = %truncate_chars(&reg_raw, 400),
            "subscribe_events(entity_registry_updated) failed"
        );
        state.registry_sub_id = None;
    }
    Ok(true)
}

async fn recv_json_frame<W: WsSession>(ws: &mut W) -> Result<(WsIncoming, String), WsError> {
    match ws.recv_frame().await? {
        Some(WsFrame::Text(text)) => {
            let parsed = serde_json::from_str(&text)?;
            Ok((parsed, text))
        }
        Some(WsFrame::Error(err)) => Err(WsError::Frame(err)),
        Some(WsFrame::Closed) | None => Err(WsError::Closed),
    }
}

trait WsStream:
    Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
    + Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
    + Unpin
    + Send
{
}

impl<T> WsStream for T where
    T: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin
        + Send
{
}

struct TungsteniteSession<S> {
    stream: S,
    heartbeat: tokio::time::Interval,
    pong_timeout: Duration,
    pong_deadline: Option<tokio::time::Instant>,
}

impl<S: WsStream> TungsteniteSession<S> {
    fn new(stream: S) -> Self {
        Self::with_timings(stream, DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_PONG_TIMEOUT)
    }

    fn with_timings(stream: S, heartbeat_interval: Duration, pong_timeout: Duration) -> Self {
        let mut heartbeat = tokio::time::interval(heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.reset();
        Self {
            stream,
            heartbeat,
            pong_timeout,
            pong_deadline: None,
        }
    }
}

impl<S: WsStream> WsSession for TungsteniteSession<S> {
    async fn send_command(&mut self, command: &WsCommand<'_>) -> Result<(), WsError> {
        let payload = Message::Text(serde_json::to_string(command)?.into());
        tokio::time::timeout(DEFAULT_SEND_TIMEOUT, self.stream.send(payload))
            .await
            .map_err(|_| WsError::Timeout("WebSocket send command".to_owned()))??;
        Ok(())
    }

    async fn recv_frame(&mut self) -> Result<Option<WsFrame>, WsError> {
        loop {
            let pong_sleep = async {
                match self.pong_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                () = pong_sleep => {
                    return Err(WsError::Timeout("heartbeat pong timeout".to_owned()));
                }
                _ = self.heartbeat.tick() => {
                    if self.pong_deadline.is_none() {
                        tokio::time::timeout(
                            DEFAULT_SEND_TIMEOUT,
                            self.stream.send(Message::Ping(Bytes::default())),
                        )
                        .await
                        .map_err(|_| WsError::Timeout("heartbeat ping send".to_owned()))??;
                        self.pong_deadline = Some(tokio::time::Instant::now() + self.pong_timeout);
                    }
                }
                item = self.stream.next() => {
                    self.pong_deadline = None;
                    match item {
                        Some(Ok(Message::Text(text))) => return Ok(Some(WsFrame::Text(text.to_string()))),
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = tokio::time::timeout(
                                DEFAULT_SEND_TIMEOUT,
                                self.stream.send(Message::Pong(payload)),
                            )
                            .await;
                        }
                        Some(Ok(Message::Close(_))) | None => return Ok(Some(WsFrame::Closed)),
                        Some(Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_))) => {}
                        Some(Err(err)) => return Ok(Some(WsFrame::Error(err.to_string()))),
                    }
                }
            }
        }
    }
}

/// Connect to Home Assistant WebSocket, authenticate, subscribe to entities, and reconnect with
/// jittered exponential backoff via `backon`.
pub async fn run_websocket_loop<FE, EFut, FA, AFut>(
    ws_url: &Url,
    token: &str,
    cfg: WsLoopConfig,
    stop_rx: &mut watch::Receiver<bool>,
    connected_tx: Option<&watch::Sender<bool>>,
    mut on_event: FE,
    mut on_aliases: Option<FA>,
) where
    FE: FnMut(EntitiesEvent, SyncPhase) -> EFut + Send,
    EFut: Future<Output = bool> + Send,
    FA: FnMut(HashMap<String, Vec<String>>) -> AFut + Send,
    AFut: Future<Output = bool> + Send,
{
    let builder = ExponentialBuilder::default()
        .with_min_delay(cfg.initial_backoff)
        .with_max_delay(cfg.max_backoff)
        .with_jitter()
        .without_max_times();
    let mut backoff = builder.build();

    while !*stop_rx.borrow() {
        let connect_result = tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
                continue;
            }
            res = tokio::time::timeout(
                DEFAULT_CONNECT_TIMEOUT,
                tokio_tungstenite::connect_async(ws_url.as_str()),
            ) => res,
        };
        let mut reset_backoff = false;
        match connect_result {
            Ok(Ok((ws_stream, _))) => {
                info!(url = %ws_url, "Connected to Home Assistant WebSocket");
                let mut session = TungsteniteSession::new(ws_stream);
                let mut subscribed_at = None;
                match drive_ws_session_async(
                    &mut session,
                    token,
                    &mut on_event,
                    stop_rx,
                    on_aliases.as_mut(),
                    cfg.batch_size,
                    connected_tx,
                    &mut subscribed_at,
                )
                .await
                {
                    Ok(()) => {
                        reset_backoff = subscribed_at.is_some_and(|t| {
                            should_reset_backoff(t.elapsed(), HEALTHY_SESSION_THRESHOLD)
                        });
                    }
                    Err(err) => warn!(error = %err, "WebSocket session ended with error"),
                }
                if let Some(tx) = connected_tx {
                    let _ = tx.send(false);
                }
            }
            Ok(Err(err)) => warn!(error = %err, "WebSocket connect failed"),
            Err(_) => warn!(
                timeout_secs = DEFAULT_CONNECT_TIMEOUT.as_secs(),
                "WebSocket connect timed out"
            ),
        }

        if *stop_rx.borrow() {
            break;
        }
        if reset_backoff {
            backoff = builder.build();
        }
        let delay = backoff
            .next()
            .unwrap_or(cfg.max_backoff)
            .max(Duration::from_millis(50));
        warn!(
            retry_in_ms = delay.as_millis(),
            "Scheduling WebSocket reconnect"
        );
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
            }
            () = tokio::time::sleep(delay) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::sync::mpsc;

    use super::*;

    struct ChannelWsStream {
        rx: mpsc::UnboundedReceiver<Result<Message, tokio_tungstenite::tungstenite::Error>>,
        tx: mpsc::UnboundedSender<Message>,
    }

    impl Stream for ChannelWsStream {
        type Item = Result<Message, tokio_tungstenite::tungstenite::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    impl Sink<Message> for ChannelWsStream {
        type Error = tokio_tungstenite::tungstenite::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            let _ = self.tx.send(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tungstenite_session_times_out_when_pong_missing() {
        let (_in_tx, in_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let stream = ChannelWsStream {
            rx: in_rx,
            tx: out_tx,
        };
        let mut session = TungsteniteSession::with_timings(
            stream,
            Duration::from_secs(5),
            Duration::from_secs(3),
        );

        let err = session.recv_frame().await.unwrap_err();
        assert!(matches!(err, WsError::Timeout(_)));
        assert!(matches!(out_rx.try_recv(), Ok(Message::Ping(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn tungstenite_session_stays_alive_when_pong_arrives() {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let stream = ChannelWsStream {
            rx: in_rx,
            tx: out_tx,
        };
        let mut session = TungsteniteSession::with_timings(
            stream,
            Duration::from_secs(5),
            Duration::from_secs(3),
        );

        let responder = tokio::spawn(async move {
            let ping = out_rx.recv().await.unwrap();
            assert!(matches!(ping, Message::Ping(_)));
            let _ = in_tx.send(Ok(Message::Pong(Bytes::default())));
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = in_tx.send(Ok(Message::Text("{\"type\":\"pong_ok\"}".into())));
        });

        let frame = session.recv_frame().await.unwrap();
        assert_eq!(
            frame,
            Some(WsFrame::Text("{\"type\":\"pong_ok\"}".to_owned()))
        );
        responder.await.unwrap();
    }
}
