//! Home Assistant outbound WebSocket client using `subscribe_entities`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use tracing::{info, warn};

pub const ENTITY_REGISTRY_BATCH_SIZE: usize = 250;
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub const DEFAULT_PONG_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Callback invoked whenever a complete entity registry alias snapshot is fetched.
pub type AliasCallback<'a> = &'a mut (dyn FnMut(HashMap<String, Vec<String>>) + Send);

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

/// Minimal async WebSocket session interface enabling deterministic unit tests.
pub trait WsSession: Send {
    fn send_json(&mut self, payload: &Value) -> impl Future<Output = Result<(), WsError>> + Send;
    fn recv_frame(&mut self) -> impl Future<Output = Result<Option<WsFrame>, WsError>> + Send;
}

#[derive(Debug, Default, Deserialize)]
struct WsIncoming {
    #[serde(rename = "type", default)]
    msg_type: Option<String>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    success: bool,
    #[serde(default)]
    event: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
}

fn list_msg(id: u64) -> Value {
    json!({"id": id, "type": "config/entity_registry/list"})
}

fn get_entries_msg(id: u64, entity_ids: &[String]) -> Value {
    json!({"id": id, "type": "config/entity_registry/get_entries", "entity_ids": entity_ids})
}

fn is_entries_result(msg: &WsIncoming) -> Option<&Value> {
    msg.success
        .then_some(msg.result.as_ref())
        .flatten()
        .filter(|v| v.is_object() || v.is_array())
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
    let items: Box<dyn Iterator<Item = (Option<&str>, &Value)>> = match registry_entries {
        Value::Object(map) => Box::new(map.iter().map(|(k, v)| (Some(k.as_str()), v))),
        Value::Array(arr) => Box::new(arr.iter().map(|v| (None, v))),
        _ => return HashMap::new(),
    };

    items
        .filter_map(|(key, entry)| {
            let obj = entry.as_object()?;
            let eid = obj
                .get("entity_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or(key)
                .filter(|s| !s.is_empty())?;
            let mut seen = HashSet::new();
            let cleaned: Vec<String> = obj
                .get("aliases")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty() && seen.insert(*text))
                .map(str::to_owned)
                .collect();
            (!cleaned.is_empty()).then(|| (eid.to_owned(), cleaned))
        })
        .collect()
}

#[must_use]
pub fn should_refresh_aliases(event: &Value) -> bool {
    let Some(ev_data) = event.get("data").and_then(Value::as_object) else {
        return false;
    };
    match ev_data.get("action").and_then(Value::as_str) {
        Some("create" | "remove") => true,
        Some("update") => {
            ev_data.contains_key("old_entity_id")
                || ev_data
                    .get("changes")
                    .and_then(Value::as_object)
                    .is_some_and(|changes| {
                        changes.contains_key("aliases") || changes.contains_key("entity_id")
                    })
        }
        _ => false,
    }
}

fn chunk_entity_ids(entity_ids: &[String], batch_size: usize) -> VecDeque<Vec<String>> {
    if batch_size == 0 || entity_ids.is_empty() {
        return VecDeque::new();
    }
    entity_ids
        .chunks(batch_size)
        .map(<[String]>::to_vec)
        .collect()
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
        ws.send_json(&list_msg(req_id)).await
    }

    async fn maybe_flush_refresh_queue<W: WsSession>(&mut self, ws: &mut W) -> Result<(), WsError> {
        if self.registry_refresh_queued {
            self.registry_refresh_queued = false;
            self.request_registry_refresh(ws).await?;
        }
        Ok(())
    }

    async fn send_next_batch_or_finish<W: WsSession>(
        &mut self,
        ws: &mut W,
        on_aliases: &mut Option<AliasCallback<'_>>,
    ) -> Result<(), WsError> {
        if let Some(chunk) = self.pending_remaining_chunks.pop_front() {
            let req_id = self.alloc_id();
            self.pending_batch_req_id = Some(req_id);
            return ws.send_json(&get_entries_msg(req_id, &chunk)).await;
        }
        let completed = std::mem::take(&mut self.pending_aliases_acc);
        if let Some(cb) = on_aliases.as_deref_mut() {
            cb(completed);
        }
        self.maybe_flush_refresh_queue(ws).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_text_frame<W: WsSession, FE: FnMut(Value, bool) + Send>(
        &mut self,
        ws: &mut W,
        text: &str,
        entities_sub_id: u64,
        first_event: &mut bool,
        on_event: &mut FE,
        on_aliases: &mut Option<AliasCallback<'_>>,
        batch_size: usize,
    ) -> Result<(), WsError> {
        let msg: WsIncoming = serde_json::from_str(text)?;
        match (msg.msg_type.as_deref(), msg.id) {
            (Some("event"), Some(id)) if id == entities_sub_id => {
                if let Some(ev) = msg.event.filter(Value::is_object) {
                    on_event(ev, *first_event);
                    *first_event = false;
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
                    let active_ids = extract_active_entity_ids(res);
                    self.pending_aliases_acc = extract_entity_aliases(res);
                    self.pending_remaining_chunks = chunk_entity_ids(&active_ids, batch_size);
                    self.send_next_batch_or_finish(ws, on_aliases).await?;
                } else {
                    warn!("config/entity_registry/list refresh failed: {text}");
                    self.maybe_flush_refresh_queue(ws).await?;
                }
            }
            (Some("result"), id)
                if self.pending_batch_req_id.is_some() && id == self.pending_batch_req_id =>
            {
                self.pending_batch_req_id = None;
                if let Some(res) = is_entries_result(&msg) {
                    self.pending_aliases_acc.extend(extract_entity_aliases(res));
                    self.send_next_batch_or_finish(ws, on_aliases).await?;
                } else {
                    warn!("config/entity_registry/get_entries refresh failed: {text}");
                    self.pending_remaining_chunks.clear();
                    self.pending_aliases_acc.clear();
                    self.maybe_flush_refresh_queue(ws).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Authenticate, sync/watch entity registry aliases, and stream `subscribe_entities` diffs.
///
/// # Errors
///
/// Returns [`WsError`] if authentication, initial subscription, or transport fails.
#[allow(clippy::implicit_hasher)]
pub async fn drive_ws_session<W, FE>(
    ws: &mut W,
    token: &str,
    mut on_event: FE,
    stop_rx: &mut watch::Receiver<bool>,
    mut on_aliases: Option<AliasCallback<'_>>,
    batch_size: usize,
) -> Result<(), WsError>
where
    W: WsSession,
    FE: FnMut(Value, bool) + Send,
{
    let mut state = SessionState::new(on_aliases.is_some());
    let entities_sub_id = tokio::time::timeout(DEFAULT_HANDSHAKE_TIMEOUT, async {
        let (auth_prompt, prompt_raw) = recv_json_frame(ws).await?;
        if auth_prompt.msg_type.as_deref() != Some("auth_required") {
            return Err(WsError::UnexpectedGreeting(prompt_raw));
        }

        ws.send_json(&json!({"type": "auth", "access_token": token}))
            .await?;
        let (auth_reply, auth_raw) = recv_json_frame(ws).await?;
        if auth_reply.msg_type.as_deref() != Some("auth_ok") {
            return Err(WsError::AuthFailed(auth_raw));
        }

        sync_initial_aliases(&mut state, ws, &mut on_aliases, batch_size).await?;

        let entities_sub_id = state.alloc_id();
        ws.send_json(&json!({"id": entities_sub_id, "type": "subscribe_entities"}))
            .await?;
        let (sub_reply, sub_raw) = state.await_result(ws, entities_sub_id).await?;
        if !sub_reply.success {
            return Err(WsError::SubscribeFailed(sub_raw));
        }
        state.maybe_flush_refresh_queue(ws).await?;
        Ok(entities_sub_id)
    })
    .await
    .map_err(|_| WsError::Timeout("initial auth/subscribe handshake".to_owned()))??;

    let mut first_event = true;
    while !*stop_rx.borrow() {
        let frame_opt = tokio::select! {
            _ = stop_rx.changed() => break,
            res = ws.recv_frame() => res?,
        };
        let Some(frame) = frame_opt else {
            break;
        };
        match frame {
            WsFrame::Text(text) => {
                state
                    .handle_text_frame(
                        ws,
                        &text,
                        entities_sub_id,
                        &mut first_event,
                        &mut on_event,
                        &mut on_aliases,
                        batch_size,
                    )
                    .await?;
            }
            WsFrame::Closed => {
                warn!("WebSocket closed");
                break;
            }
            WsFrame::Error(err) => {
                warn!("WebSocket errored: {err}");
                break;
            }
        }
    }
    Ok(())
}

async fn sync_initial_aliases<W: WsSession>(
    state: &mut SessionState,
    ws: &mut W,
    on_aliases: &mut Option<AliasCallback<'_>>,
    batch_size: usize,
) -> Result<(), WsError> {
    if !state.has_alias_cb {
        return Ok(());
    }
    let list_id = state.alloc_id();
    ws.send_json(&list_msg(list_id)).await?;
    let (list_reply, list_raw) = state.await_result(ws, list_id).await?;
    if list_reply.success
        && let Some(result) = list_reply.result.as_ref().filter(|v| v.is_array())
    {
        let active_ids = extract_active_entity_ids(result);
        let mut aliases = extract_entity_aliases(result);
        let mut batches_ok = true;
        for chunk in chunk_entity_ids(&active_ids, batch_size) {
            let batch_id = state.alloc_id();
            ws.send_json(&get_entries_msg(batch_id, &chunk)).await?;
            let (batch_reply, batch_raw) = state.await_result(ws, batch_id).await?;
            if let Some(res) = is_entries_result(&batch_reply) {
                aliases.extend(extract_entity_aliases(res));
            } else {
                warn!("config/entity_registry/get_entries failed: {batch_raw}");
                batches_ok = false;
                break;
            }
        }
        if batches_ok && let Some(cb) = on_aliases.as_deref_mut() {
            cb(aliases);
        }
    } else {
        warn!("config/entity_registry/list failed: {list_raw}");
    }

    let reg_sub_id = state.alloc_id();
    state.registry_sub_id = Some(reg_sub_id);
    ws.send_json(&json!({
        "id": reg_sub_id,
        "type": "subscribe_events",
        "event_type": "entity_registry_updated",
    }))
    .await?;
    let (reg_reply, reg_raw) = state.await_result(ws, reg_sub_id).await?;
    if !reg_reply.success {
        warn!("subscribe_events(entity_registry_updated) failed: {reg_raw}");
        state.registry_sub_id = None;
    }
    Ok(())
}

async fn recv_json_frame<W: WsSession>(ws: &mut W) -> Result<(WsIncoming, String), WsError> {
    match ws.recv_frame().await? {
        Some(WsFrame::Text(text)) => {
            let parsed = serde_json::from_str(&text)?;
            Ok((parsed, text))
        }
        Some(WsFrame::Closed | WsFrame::Error(_)) | None => Err(WsError::Closed),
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
    async fn send_json(&mut self, payload: &Value) -> Result<(), WsError> {
        self.stream
            .send(Message::Text(serde_json::to_string(payload)?.into()))
            .await?;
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
                        self.stream.send(Message::Ping(Bytes::default())).await?;
                        self.pong_deadline = Some(tokio::time::Instant::now() + self.pong_timeout);
                    }
                }
                item = self.stream.next() => {
                    self.pong_deadline = None;
                    match item {
                        Some(Ok(Message::Text(text))) => return Ok(Some(WsFrame::Text(text.to_string()))),
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = self.stream.send(Message::Pong(payload)).await;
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
/// exponential backoff (`initial_backoff` up to `max_backoff`).
#[expect(
    clippy::too_many_arguments,
    reason = "WebSocket reconnection loop accepts explicit callbacks and backoff bounds"
)]
pub async fn run_websocket_loop<FE, FA>(
    ws_url: &str,
    token: &str,
    mut on_event: FE,
    stop_rx: &mut watch::Receiver<bool>,
    mut on_aliases: Option<FA>,
    connected_tx: Option<&watch::Sender<bool>>,
    initial_backoff: Duration,
    max_backoff: Duration,
) where
    FE: FnMut(Value, bool) + Send,
    FA: FnMut(HashMap<String, Vec<String>>) + Send,
{
    let mut backoff = initial_backoff;

    while !*stop_rx.borrow() {
        let connect_result = tokio::select! {
            _ = stop_rx.changed() => break,
            res = tokio::time::timeout(DEFAULT_CONNECT_TIMEOUT, tokio_tungstenite::connect_async(ws_url)) => res,
        };
        match connect_result {
            Ok(Ok((ws_stream, _))) => {
                info!("Connected to {ws_url}");
                if let Some(tx) = connected_tx {
                    let _ = tx.send(true);
                }
                let mut session = TungsteniteSession::new(ws_stream);
                let alias_ref: Option<AliasCallback<'_>> =
                    on_aliases.as_mut().map(|f| f as AliasCallback<'_>);
                match drive_ws_session(
                    &mut session,
                    token,
                    &mut on_event,
                    stop_rx,
                    alias_ref,
                    ENTITY_REGISTRY_BATCH_SIZE,
                )
                .await
                {
                    Ok(()) => backoff = initial_backoff,
                    Err(err) => warn!(
                        "WebSocket loop error ({err}); retrying in {}s",
                        backoff.as_secs()
                    ),
                }
                if let Some(tx) = connected_tx {
                    let _ = tx.send(false);
                }
            }
            Ok(Err(err)) => warn!(
                "WebSocket loop error ({err}); retrying in {}s",
                backoff.as_secs()
            ),
            Err(_) => warn!(
                "WebSocket connect timed out after {}s; retrying in {}s",
                DEFAULT_CONNECT_TIMEOUT.as_secs(),
                backoff.as_secs()
            ),
        }

        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = stop_rx.changed() => break,
            () = tokio::time::sleep(backoff.max(Duration::from_millis(50))) => {}
        }
        backoff = backoff.saturating_mul(2).min(max_backoff);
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
