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
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::format::now_epoch_secs;
use crate::github::GitHubApi;
use crate::orchestrator::Orchestrator;
use crate::store::PhaseUpdateOutcome;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const MAX_CACHE_STREAMS_PER_PEER: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_KIND_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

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

async fn handle_control_stream<G: GitHubApi>(
    host: String,
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    orch: Orchestrator<G>,
    shutdown: CancellationToken,
) {
    let (tx, mut rx) = mpsc::channel::<ServerMessage>(128);
    let (conn_id, session_cancel) = orch
        .sessions
        .register(&host, tx.clone(), connection_path_kind(&conn))
        .await;
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, write_frame(&mut send, &msg)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        let _ = send.finish();
    });

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut nonce = 0u64;

    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = session_cancel.cancelled() => break,
            _ = heartbeat.tick() => {
                nonce += 1;
                if tx.try_send(ServerMessage::Heartbeat { nonce }).is_err() {
                    tracing::warn!(host = %host, "heartbeat queue full or closed; closing control stream");
                    break;
                }
            }
            frame = read_frame::<_, AgentMessage>(&mut recv) => match frame {
                Ok(Some(msg)) => {
                    if !handle_agent_msg(&host, conn_id, &conn, &tx, &orch, msg).await {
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
        AgentMessage::HeartbeatAck { path_kind, .. } => {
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
                if let Err(err) =
                    orch.store
                        .update_host_path(host, effective_path, now_epoch_secs())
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
            orch.handle_log_chunk(host, chunk.deployment_id, chunk.seq, &chunk.text);
        }
        AgentMessage::PendingReport(report) => {
            return handle_pending_report(host, tx, orch, &report).await;
        }
    }
    true
}

async fn serve_incoming_conn<G: GitHubApi>(
    incoming: iroh::endpoint::Incoming,
    peers: Arc<BTreeMap<EndpointId, String>>,
    orch: Orchestrator<G>,
    http: Client,
    harmonia: String,
    stop: CancellationToken,
) {
    let conn = tokio::select! {
        () = stop.cancelled() => return,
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
    let Some(host) = peers.get(&remote_id).cloned() else {
        tracing::warn!(remote_id = %remote_id, "rejecting unauthorized Iroh peer");
        conn.close(1u32.into(), b"unauthorized");
        return;
    };
    let cache_sem = Arc::new(Semaphore::new(MAX_CACHE_STREAMS_PER_PEER));
    tracing::info!(host = %host, remote_id = %remote_id, "accepted authenticated agent");
    loop {
        let (mut send, mut recv) = tokio::select! {
            () = stop.cancelled() => break,
            bi = conn.accept_bi() => match bi {
                Ok(pair) => pair,
                Err(_) => break,
            }
        };
        let peer_host = host.clone();
        let peer_conn = conn.clone();
        let peer_orch = orch.clone();
        let client = http.clone();
        let base = harmonia.clone();
        let peer_stop = stop.clone();
        let peer_cache_sem = Arc::clone(&cache_sem);
        tokio::spawn(async move {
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
}

/// Accept loop serving mutually-authenticated `deploy-agent` peers over `endpoint`.
///
/// # Panics
/// Panics only if building the default `reqwest` HTTP client fails.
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

    let http_client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build Harmonia HTTP client");
    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    tracing::info!(endpoint_id = %endpoint.id(), peer_count = peers.len(), "Iroh hub accepting connections");

    loop {
        let permit = tokio::select! {
            () = shutdown.cancelled() => break,
            res = Arc::clone(&conn_sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            }
        };
        let incoming = tokio::select! {
            () = shutdown.cancelled() => break,
            next = endpoint.accept() => match next {
                Some(inc) => inc,
                None => break,
            }
        };
        let peers = Arc::clone(&peers);
        let orch = orch.clone();
        let http = http_client.clone();
        let harmonia = harmonia_url.clone();
        let stop = shutdown.clone();
        tokio::spawn(async move {
            let _conn_permit = permit;
            serve_incoming_conn(incoming, peers, orch, http, harmonia, stop).await;
        });
    }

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
