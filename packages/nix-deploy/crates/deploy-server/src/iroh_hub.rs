//! Iroh hub accepting authenticated agents, handling control RPC, and proxying Harmonia.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{
    AgentMessage, CacheMethod, CacheRequest, CacheResponseHead, DEPLOY_ALPN, PathKind,
    ServerMessage, StreamKind, validate_cache_path,
};
use futures_util::StreamExt;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointId};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use reqwest::Client;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::format::now_epoch_secs;
use crate::github::GitHubApi;
use crate::orchestrator::Orchestrator;
use crate::store::PhaseUpdateOutcome;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_PENDING_HANDSHAKES: usize = 32;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const MAX_CACHE_STREAMS_PER_PEER: usize = 32;
const MAX_BI_STREAMS_PER_PEER: usize = MAX_CACHE_STREAMS_PER_PEER + 4;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_KIND_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct HeartbeatTracker {
    last_sent_nonce: u64,
    last_acked_nonce: u64,
    unacked_since: Option<tokio::time::Instant>,
}

impl HeartbeatTracker {
    const fn new() -> Self {
        Self {
            last_sent_nonce: 0,
            last_acked_nonce: 0,
            unacked_since: None,
        }
    }

    fn record_tick(&mut self, now: tokio::time::Instant, timeout: Duration) -> Option<u64> {
        if let Some(since) = self.unacked_since
            && now.saturating_duration_since(since) >= timeout
        {
            return None;
        }
        self.last_sent_nonce += 1;
        self.unacked_since.get_or_insert(now);
        Some(self.last_sent_nonce)
    }

    fn record_ack(&mut self, nonce: u64, now: tokio::time::Instant) -> bool {
        if nonce <= self.last_acked_nonce || nonce > self.last_sent_nonce {
            return false;
        }
        self.last_acked_nonce = nonce;
        self.unacked_since = (nonce < self.last_sent_nonce).then_some(now);
        true
    }
}

fn connection_path_kind(conn: &Connection) -> PathKind {
    let paths = conn.paths();
    let Some(selected) = paths.iter().find(iroh::endpoint::Path::is_selected) else {
        return PathKind::Unknown;
    };
    if selected.is_ip() {
        PathKind::Direct
    } else if selected.is_relay() {
        PathKind::Relayed
    } else {
        PathKind::Unknown
    }
}

async fn write_cache_error(send: &mut SendStream, status: u16) {
    let _ = tokio::time::timeout(
        WRITE_TIMEOUT,
        write_frame(
            send,
            &CacheResponseHead {
                status,
                content_type: Some("text/plain; charset=utf-8".to_owned()),
                content_length: None,
            },
        ),
    )
    .await;
    let _ = send.finish();
}

async fn handle_cache_proxy(
    client: &Client,
    harmonia_url: &str,
    req: CacheRequest,
    mut send: SendStream,
    shutdown: CancellationToken,
) {
    if validate_cache_path(&req.path).is_err() {
        write_cache_error(&mut send, 404).await;
        return;
    }
    let url = format!("{}{}", harmonia_url.trim_end_matches('/'), req.path);
    let builder = match req.method {
        CacheMethod::Get => client.get(&url),
        CacheMethod::Head => client.head(&url),
    };
    let resp = tokio::select! {
        () = shutdown.cancelled() => return,
        res = builder.send() => match res {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(url, error = %err, "harmonia proxy upstream error");
                write_cache_error(&mut send, 502).await;
                return;
            }
        }
    };
    let head = CacheResponseHead {
        status: resp.status().as_u16(),
        content_type: resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        content_length: resp.content_length(),
    };
    let head_res = tokio::select! {
        () = shutdown.cancelled() => return,
        res = tokio::time::timeout(WRITE_TIMEOUT, write_frame(&mut send, &head)) => res,
    };
    if !matches!(head_res, Ok(Ok(()))) {
        return;
    }
    if req.method == CacheMethod::Get {
        let mut body_stream = resp.bytes_stream();
        loop {
            let next_chunk = tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = send.reset(0u32.into());
                    return;
                }
                chunk = body_stream.next() => chunk,
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            match chunk {
                Ok(bytes) => {
                    let write_res = tokio::select! {
                        () = shutdown.cancelled() => {
                            let _ = send.reset(0u32.into());
                            return;
                        }
                        res = tokio::time::timeout(WRITE_TIMEOUT, send.write_all(&bytes)) => res,
                    };
                    if !matches!(write_res, Ok(Ok(()))) {
                        break;
                    }
                }
                Err(err) => {
                    tracing::warn!(url, error = %err, "harmonia stream interrupted");
                    let _ = send.reset(1u32.into());
                    return;
                }
            }
        }
    }
    let _ = send.finish();
}

async fn run_control_writer<W: AsyncWrite + Unpin + Send>(
    host: String,
    mut send: W,
    mut rx: mpsc::Receiver<ServerMessage>,
    hb_state: Arc<std::sync::Mutex<HeartbeatTracker>>,
    heartbeat_interval: Duration,
    heartbeat_timeout: Duration,
    session_cancel: CancellationToken,
) -> W {
    let mut heartbeat = tokio::time::interval(heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let msg = tokio::select! {
            () = session_cancel.cancelled() => break,
            maybe_msg = rx.recv() => {
                let Some(msg) = maybe_msg else { break };
                msg
            }
            now = heartbeat.tick() => {
                let next_nonce = hb_state
                    .lock()
                    .expect("heartbeat mutex poisoned")
                    .record_tick(now, heartbeat_timeout);
                let Some(nonce) = next_nonce else {
                    tracing::warn!(host = %host, "agent heartbeat timed out; closing control stream");
                    session_cancel.cancel();
                    break;
                };
                ServerMessage::Heartbeat { nonce }
            }
        };
        if !matches!(
            tokio::time::timeout(WRITE_TIMEOUT, write_frame(&mut send, &msg)).await,
            Ok(Ok(()))
        ) {
            tracing::warn!(host = %host, "control stream write failed or timed out");
            session_cancel.cancel();
            break;
        }
    }
    send
}

async fn run_control_reader<R, F, Fut>(
    host: &str,
    mut recv: R,
    shutdown: &CancellationToken,
    session_cancel: &CancellationToken,
    mut on_msg: F,
) where
    R: AsyncRead + Unpin + Send,
    F: FnMut(AgentMessage) -> Fut + Send,
    Fut: std::future::Future<Output = bool> + Send,
{
    // `read_frame` is not cancel-safe; only select it against loop-exiting cancellation tokens.
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = session_cancel.cancelled() => break,
            frame = read_frame::<_, AgentMessage>(&mut recv) => match frame {
                Ok(Some(msg)) => {
                    if !on_msg(msg).await {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::warn!(host = %host, error = %err, "control stream read error");
                    break;
                }
            }
        }
    }
}

async fn handle_control_stream<G: GitHubApi>(
    host: String,
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    orch: Orchestrator<G>,
    shutdown: CancellationToken,
) {
    let (tx, rx) = mpsc::channel::<ServerMessage>(128);
    let (conn_id, session_cancel) = orch
        .sessions
        .register(&host, tx.clone(), connection_path_kind(&conn))
        .await;
    let hb_state = Arc::new(std::sync::Mutex::new(HeartbeatTracker::new()));
    let writer = tokio::spawn({
        let host = host.clone();
        let hb_state = Arc::clone(&hb_state);
        let cancel = session_cancel.clone();
        async move {
            let mut send = run_control_writer(
                host,
                send,
                rx,
                hb_state,
                HEARTBEAT_INTERVAL,
                HEARTBEAT_TIMEOUT,
                cancel,
            )
            .await;
            let _ = send.finish();
        }
    });

    run_control_reader(&host, recv, &shutdown, &session_cancel, |msg| {
        handle_agent_msg(&host, conn_id, &conn, &tx, &orch, &hb_state, msg)
    })
    .await;

    session_cancel.cancel();
    writer.abort();
    orch.sessions.unregister(&host, conn_id).await;
    tracing::info!(host = %host, "agent control stream closed");
}

struct HelloInfo<'a> {
    claimed_host: &'a str,
    current_system: Option<&'a str>,
    booted_system: Option<&'a str>,
    active_deployment_id: Option<u64>,
    path_kind: PathKind,
}

async fn handle_hello_msg<G: GitHubApi>(
    host: &str,
    conn_id: u64,
    conn: &Connection,
    tx: &mpsc::Sender<ServerMessage>,
    orch: &Orchestrator<G>,
    info: HelloInfo<'_>,
) -> bool {
    if info.claimed_host != host {
        tracing::warn!(
            authenticated_host = host,
            claimed_host = info.claimed_host,
            "ignoring mismatched host claim in Hello"
        );
    }
    let observed_path = connection_path_kind(conn);
    let effective_path = if matches!(observed_path, PathKind::Unknown) {
        info.path_kind
    } else {
        observed_path
    };
    orch.sessions
        .set_path_kind(host, conn_id, effective_path)
        .await;
    match orch
        .handle_hello(
            host,
            conn_id,
            info.current_system,
            info.booted_system,
            info.active_deployment_id,
            effective_path,
        )
        .await
    {
        Ok(Some(reply)) => {
            if tx.try_send(reply).is_err() {
                tracing::warn!(host, "control queue full or closed sending Hello reply");
                return false;
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(host, error = %format!("{err:#}"), "Hello reconciliation failed");
        }
    }
    true
}

async fn handle_pending_report<G: GitHubApi>(
    host: &str,
    tx: &mpsc::Sender<ServerMessage>,
    orch: &Orchestrator<G>,
    report: &deploy_protocol::PhaseReport,
) -> bool {
    match orch.handle_phase_update(host, report).await {
        Ok(PhaseUpdateOutcome::Updated(_) | PhaseUpdateOutcome::NotFound) => {
            if tx
                .try_send(ServerMessage::AckReport {
                    deployment_id: report.deployment_id,
                })
                .is_err()
            {
                tracing::warn!(host, "control queue full or closed sending AckReport");
                return false;
            }
        }
        Ok(PhaseUpdateOutcome::WrongHost) => {
            tracing::warn!(
                host,
                deployment_id = report.deployment_id,
                "rejected cross-host PendingReport without ack"
            );
        }
        Err(err) => {
            tracing::warn!(
                host,
                deployment_id = report.deployment_id,
                error = %format!("{err:#}"),
                "failed to persist PendingReport; withholding ack"
            );
        }
    }
    true
}

async fn handle_agent_msg<G: GitHubApi>(
    host: &str,
    conn_id: u64,
    conn: &Connection,
    tx: &mpsc::Sender<ServerMessage>,
    orch: &Orchestrator<G>,
    hb_state: &std::sync::Mutex<HeartbeatTracker>,
    msg: AgentMessage,
) -> bool {
    match msg {
        AgentMessage::Hello {
            host: claimed_host,
            current_system,
            booted_system,
            active_deployment_id,
            path_kind,
        } => {
            return handle_hello_msg(
                host,
                conn_id,
                conn,
                tx,
                orch,
                HelloInfo {
                    claimed_host: &claimed_host,
                    current_system: current_system.as_deref(),
                    booted_system: booted_system.as_deref(),
                    active_deployment_id,
                    path_kind,
                },
            )
            .await;
        }
        AgentMessage::HeartbeatAck { nonce, path_kind } => {
            let valid = hb_state
                .lock()
                .expect("heartbeat mutex poisoned")
                .record_ack(nonce, tokio::time::Instant::now());
            if !valid {
                tracing::debug!(
                    host,
                    nonce,
                    "ignoring stale or unexpected HeartbeatAck nonce"
                );
                return true;
            }
            if orch.sessions.is_current(host, conn_id).await {
                let observed_path = connection_path_kind(conn);
                let effective_path = if matches!(observed_path, PathKind::Unknown) {
                    path_kind
                } else {
                    observed_path
                };
                orch.sessions
                    .set_path_kind(host, conn_id, effective_path)
                    .await;
                let host_owned = host.to_owned();
                if let Err(err) = orch
                    .store
                    .run(move |store| {
                        store.update_host_path(&host_owned, effective_path, now_epoch_secs())
                    })
                    .await
                {
                    tracing::warn!(host, error = %format!("{err:#}"), "failed to persist host path");
                }
            }
        }
        AgentMessage::VerifyRequest { nonce } => {
            if tx.try_send(ServerMessage::VerifyAck { nonce }).is_err() {
                tracing::warn!(host, "control queue full or closed sending VerifyAck");
                return false;
            }
        }
        AgentMessage::PhaseUpdate(report) => match orch.handle_phase_update(host, &report).await {
            Ok(PhaseUpdateOutcome::Updated(_) | PhaseUpdateOutcome::NotFound) => {}
            Ok(PhaseUpdateOutcome::WrongHost) => {
                tracing::warn!(
                    host,
                    deployment_id = report.deployment_id,
                    "rejected cross-host PhaseUpdate"
                );
            }
            Err(err) => {
                tracing::warn!(
                    host,
                    deployment_id = report.deployment_id,
                    error = %format!("{err:#}"),
                    "failed to persist PhaseUpdate"
                );
            }
        },
        AgentMessage::LogChunk(chunk) => {
            orch.handle_log_chunk(host, chunk.deployment_id, chunk.seq, &chunk.text)
                .await;
        }
        AgentMessage::PendingReport(report) => {
            return handle_pending_report(host, tx, orch, &report).await;
        }
    }
    true
}

struct HubContext<G: GitHubApi> {
    peers: Arc<BTreeMap<EndpointId, String>>,
    conn_sem: Arc<Semaphore>,
    orch: Orchestrator<G>,
    http: Client,
    harmonia: String,
    stop: CancellationToken,
    tasks: TaskTracker,
}

async fn serve_incoming_conn<G: GitHubApi>(
    incoming: iroh::endpoint::Incoming,
    handshake_permit: tokio::sync::OwnedSemaphorePermit,
    ctx: Arc<HubContext<G>>,
) {
    let conn = tokio::select! {
        () = ctx.stop.cancelled() => return,
        res = tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming) => match res {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "incoming Iroh handshake failed");
                return;
            }
            Err(_) => {
                tracing::debug!("incoming Iroh handshake timed out");
                return;
            }
        }
    };
    let remote_id = conn.remote_id();
    let Some(host) = ctx.peers.get(&remote_id).cloned() else {
        tracing::warn!(remote_id = %remote_id, "rejecting unauthorized Iroh peer");
        conn.close(1u32.into(), b"unauthorized");
        return;
    };
    // Release the unauthenticated handshake slot before claiming an authenticated peer slot.
    drop(handshake_permit);
    let Ok(_conn_permit) = Arc::clone(&ctx.conn_sem).try_acquire_owned() else {
        tracing::warn!(host = %host, "rejecting authenticated peer: connection limit reached");
        conn.close(2u32.into(), b"busy");
        return;
    };

    let bi_sem = Arc::new(Semaphore::new(MAX_BI_STREAMS_PER_PEER));
    let cache_sem = Arc::new(Semaphore::new(MAX_CACHE_STREAMS_PER_PEER));
    let peer_tasks = TaskTracker::new();
    tracing::info!(host = %host, remote_id = %remote_id, "accepted authenticated agent");
    loop {
        let (mut send, mut recv) = tokio::select! {
            () = ctx.stop.cancelled() => break,
            bi = conn.accept_bi() => match bi {
                Ok(pair) => pair,
                Err(_) => break,
            }
        };
        let Ok(bi_permit) = Arc::clone(&bi_sem).try_acquire_owned() else {
            tracing::warn!(host = %host, "per-peer bi-stream limit reached; dropping stream");
            let _ = send.reset(3u32.into());
            continue;
        };
        let peer_host = host.clone();
        let peer_conn = conn.clone();
        let peer_orch = ctx.orch.clone();
        let client = ctx.http.clone();
        let base = ctx.harmonia.clone();
        let peer_stop = ctx.stop.clone();
        let peer_cache_sem = Arc::clone(&cache_sem);
        peer_tasks.spawn(async move {
            let _bi_guard = bi_permit;
            let kind = tokio::select! {
                () = peer_stop.cancelled() => return,
                res = tokio::time::timeout(STREAM_KIND_TIMEOUT, read_frame::<_, StreamKind>(&mut recv)) => match res {
                    Ok(Ok(Some(kind))) => kind,
                    Ok(Ok(None)) => return,
                    Ok(Err(err)) => {
                        tracing::warn!(host = %peer_host, error = %err, "malformed StreamKind frame");
                        let _ = send.finish();
                        return;
                    }
                    Err(_) => {
                        tracing::debug!(host = %peer_host, "timed out reading StreamKind frame");
                        let _ = send.finish();
                        return;
                    }
                }
            };
            match kind {
                StreamKind::Control => {
                    handle_control_stream(peer_host, peer_conn, send, recv, peer_orch, peer_stop)
                        .await;
                }
                StreamKind::CacheProxy(req) => {
                    let Ok(cache_permit) = peer_cache_sem.try_acquire_owned() else {
                        tracing::warn!(host = %peer_host, "per-peer cache stream limit reached");
                        write_cache_error(&mut send, 503).await;
                        return;
                    };
                    let _guard = cache_permit;
                    handle_cache_proxy(&client, &base, req, send, peer_stop).await;
                }
            }
        });
    }
    peer_tasks.close();
    let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, peer_tasks.wait()).await;
}

/// Accept loop serving mutually-authenticated `deploy-agent` peers over `endpoint`.
pub async fn run_iroh_hub<G: GitHubApi>(
    endpoint: Endpoint,
    peers: Arc<BTreeMap<EndpointId, String>>,
    harmonia_url: String,
    disable_mdns: bool,
    orch: Orchestrator<G>,
    shutdown: CancellationToken,
) {
    if !disable_mdns {
        match MdnsAddressLookup::builder().build(endpoint.id()) {
            Ok(mdns) => {
                if let Ok(services) = endpoint.address_lookup() {
                    services.add(mdns);
                }
            }
            Err(err) => tracing::warn!(error = %err, "mDNS address lookup unavailable"),
        }
    }

    let http_client = match Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            tracing::error!(error = %err, "failed to build Harmonia HTTP client");
            endpoint.close().await;
            return;
        }
    };
    let handshake_sem = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
    let ctx = Arc::new(HubContext {
        peers,
        conn_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
        orch,
        http: http_client,
        harmonia: harmonia_url,
        stop: shutdown.clone(),
        tasks: TaskTracker::new(),
    });
    tracing::info!(endpoint_id = %endpoint.id(), peer_count = ctx.peers.len(), "Iroh hub accepting connections");

    loop {
        let incoming = tokio::select! {
            () = shutdown.cancelled() => break,
            next = endpoint.accept() => match next {
                Some(inc) => inc,
                None => break,
            }
        };
        let Ok(handshake_permit) = Arc::clone(&handshake_sem).try_acquire_owned() else {
            tracing::debug!("dropping incoming handshake: pending handshake limit reached");
            drop(incoming);
            continue;
        };
        let ctx_c = Arc::clone(&ctx);
        ctx.tasks
            .spawn(serve_incoming_conn(incoming, handshake_permit, ctx_c));
    }

    ctx.tasks.close();
    let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, ctx.tasks.wait()).await;
    endpoint.close().await;
}

/// Helper building an `Endpoint` bound with `DEPLOY_ALPN` and `presets::N0`.
///
/// # Errors
/// Returns an error if binding the endpoint fails.
pub async fn bind_server_endpoint(secret_key: iroh_base::SecretKey) -> anyhow::Result<Endpoint> {
    Endpoint::builder(iroh::endpoint::presets::N0)
        .secret_key(secret_key)
        .alpns(vec![DEPLOY_ALPN.to_vec()])
        .bind()
        .await
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[test]
    fn heartbeat_tracker_validates_nonces_and_expires() {
        let start = tokio::time::Instant::now();
        let timeout = Duration::from_secs(90);
        let mut tracker = HeartbeatTracker::new();

        // Unsolicited / zero nonce rejected.
        assert!(!tracker.record_ack(0, start));
        assert!(!tracker.record_ack(1, start));

        assert_eq!(tracker.record_tick(start, timeout), Some(1));
        assert!(!tracker.record_ack(2, start));
        assert!(tracker.record_ack(1, start + Duration::from_secs(1)));
        // Duplicate nonce rejected.
        assert!(!tracker.record_ack(1, start + Duration::from_secs(2)));

        let t2 = start + Duration::from_secs(30);
        assert_eq!(tracker.record_tick(t2, timeout), Some(2));
        // Unacked heartbeat expires after timeout.
        assert_eq!(tracker.record_tick(t2 + timeout, timeout), None);
    }

    #[tokio::test]
    async fn control_reader_and_writer_handle_partial_frames_across_heartbeat_ticks() {
        let (mut client_w, server_r) = tokio::io::duplex(4096);
        let (server_w, mut client_r) = tokio::io::duplex(4096);
        let shutdown = CancellationToken::new();
        let session_cancel = CancellationToken::new();
        let hb_state = Arc::new(std::sync::Mutex::new(HeartbeatTracker::new()));

        let (_tx, rx) = mpsc::channel(4);
        let writer_task = tokio::spawn({
            let hb_state = Arc::clone(&hb_state);
            let cancel = session_cancel.clone();
            async move {
                let _ = run_control_writer(
                    "nephele".to_owned(),
                    server_w,
                    rx,
                    hb_state,
                    Duration::from_millis(15),
                    Duration::from_secs(5),
                    cancel,
                )
                .await;
            }
        });

        let msg = AgentMessage::Hello {
            host: "nephele".to_owned(),
            current_system: Some("/nix/store/aaaa-sys".to_owned()),
            booted_system: None,
            active_deployment_id: None,
            path_kind: PathKind::Direct,
        };
        let payload = serde_json::to_vec(&msg).expect("serialize");
        let len = u32::try_from(payload.len()).expect("len").to_be_bytes();
        // Split header and payload across multiple heartbeat ticks.
        client_w.write_all(&len[..2]).await.expect("hdr1");
        tokio::time::sleep(Duration::from_millis(40)).await;
        client_w.write_all(&len[2..]).await.expect("hdr2");
        tokio::time::sleep(Duration::from_millis(40)).await;
        client_w.write_all(&payload[..5]).await.expect("body1");
        tokio::time::sleep(Duration::from_millis(40)).await;
        client_w.write_all(&payload[5..]).await.expect("body2");
        drop(client_w);

        let mut received = Vec::new();
        run_control_reader("nephele", server_r, &shutdown, &session_cancel, |m| {
            received.push(m);
            std::future::ready(true)
        })
        .await;
        assert_eq!(received, vec![msg]);

        let hb: ServerMessage = read_frame(&mut client_r)
            .await
            .expect("read hb")
            .expect("hb");
        assert!(matches!(hb, ServerMessage::Heartbeat { nonce: 1 }));
        session_cancel.cancel();
        let _ = writer_task.await;
    }
}
