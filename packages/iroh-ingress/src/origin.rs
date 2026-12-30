//! Origin connector: maintains outbound QUIC session to the edge and forwards streams locally.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::Endpoint;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use iroh_base::{EndpointAddr, SecretKey, TransportAddr};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::ALPN;
use crate::config::OriginConfig;
use crate::proxy::relay_bidirectional;
use crate::quic::bind_origin_endpoint;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const STABLE_SESSION_THRESHOLD: Duration = Duration::from_secs(10);

/// Run the origin connector until `shutdown` is cancelled.
///
/// Signals `systemd` `READY=1` immediately after binding the local Iroh endpoint
/// so host activation never deadlocks if the edge host is temporarily unreachable.
///
/// # Errors
/// Returns an error if config validation or binding the local Iroh endpoint fails.
pub async fn run_origin(
    cfg: OriginConfig,
    secret_key: SecretKey,
    shutdown: CancellationToken,
    notify_systemd: bool,
) -> anyhow::Result<()> {
    cfg.validate()?;
    let endpoint = bind_origin_endpoint(secret_key).await?;
    if notify_systemd {
        let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]);
    }
    tracing::info!(
        edge_endpoint = %cfg.edge_endpoint,
        edge_endpoint_id = %cfg.edge_endpoint_id,
        backend_addr = %cfg.backend_addr,
        "iroh-ingress origin started"
    );

    let tracker = TaskTracker::new();
    let conn_sem = Arc::new(Semaphore::new(cfg.max_connections));
    let mut backoff = INITIAL_BACKOFF;

    while !shutdown.is_cancelled() {
        let session_started = Instant::now();
        match connect_edge(&endpoint, &cfg, &shutdown).await {
            Some(Ok(conn)) => {
                tracing::info!(
                    edge_endpoint_id = %conn.remote_id(),
                    conn_id = conn.stable_id(),
                    "connected to edge"
                );
                serve_edge_session(&conn, &cfg, &conn_sem, &tracker, &shutdown).await;
                if session_started.elapsed() >= STABLE_SESSION_THRESHOLD {
                    backoff = INITIAL_BACKOFF;
                }
            }
            Some(Err(err)) => {
                tracing::warn!(
                    edge_endpoint = %cfg.edge_endpoint,
                    error = format!("{err:#}"),
                    retry_ms = backoff.as_millis(),
                    "failed to connect to edge"
                );
            }
            None => break,
        }

        if shutdown.is_cancelled() {
            break;
        }
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }

    endpoint.close().await;
    tracker.close();
    let _ = timeout(Duration::from_secs(5), tracker.wait()).await;
    Ok(())
}

async fn connect_edge(
    endpoint: &Endpoint,
    cfg: &OriginConfig,
    shutdown: &CancellationToken,
) -> Option<anyhow::Result<Connection>> {
    let addrs = tokio::select! {
        () = shutdown.cancelled() => return None,
        res = timeout(RESOLVE_TIMEOUT, lookup_host(&cfg.edge_endpoint)) => {
            match res {
                Ok(Ok(iter)) => iter.collect::<Vec<SocketAddr>>(),
                Ok(Err(err)) => return Some(Err(anyhow::anyhow!("resolve {}: {err}", cfg.edge_endpoint))),
                Err(_) => return Some(Err(anyhow::anyhow!("timed out resolving {}", cfg.edge_endpoint))),
            }
        }
    };
    if addrs.is_empty() {
        return Some(Err(anyhow::anyhow!(
            "edge endpoint {} resolved to zero addresses",
            cfg.edge_endpoint
        )));
    }

    let endpoint_addr = EndpointAddr::from_parts(
        cfg.edge_endpoint_id,
        addrs.into_iter().map(TransportAddr::Ip),
    );
    let conn = tokio::select! {
        () = shutdown.cancelled() => return None,
        res = timeout(CONNECT_TIMEOUT, endpoint.connect(endpoint_addr, ALPN)) => {
            match res {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => return Some(Err(err.into())),
                Err(_) => return Some(Err(anyhow::anyhow!("timed out connecting to edge {}", cfg.edge_endpoint_id))),
            }
        }
    };

    if conn.remote_id() != cfg.edge_endpoint_id {
        conn.close(VarInt::from_u32(1), b"edge id mismatch");
        return Some(Err(anyhow::anyhow!(
            "edge endpoint id mismatch: expected {}, got {}",
            cfg.edge_endpoint_id,
            conn.remote_id()
        )));
    }
    Some(Ok(conn))
}

async fn serve_edge_session(
    conn: &Connection,
    cfg: &OriginConfig,
    conn_sem: &Arc<Semaphore>,
    tracker: &TaskTracker,
    shutdown: &CancellationToken,
) {
    let backend_addr = cfg.backend_addr;
    let connect_timeout = cfg.backend_connect_timeout();
    let idle_timeout = cfg.idle_timeout();

    loop {
        let (mut quic_send, quic_recv) = tokio::select! {
            () = shutdown.cancelled() => {
                conn.close(VarInt::from_u32(0), b"shutdown");
                return;
            }
            res = conn.accept_bi() => match res {
                Ok(pair) => pair,
                Err(err) => {
                    let stats = conn.stats();
                    tracing::info!(
                        error = %err,
                        sent_packets = stats.sent_packets,
                        lost_packets = stats.lost_packets,
                        "edge QUIC session closed"
                    );
                    return;
                }
            }
        };

        let Ok(permit) = Arc::clone(conn_sem).try_acquire_owned() else {
            tracing::warn!("origin connection limit reached; resetting stream");
            let _ = quic_send.reset(VarInt::from_u32(3));
            drop(quic_recv);
            continue;
        };

        tracker.spawn(async move {
            let _permit = permit;
            forward_stream(
                quic_send,
                quic_recv,
                backend_addr,
                connect_timeout,
                idle_timeout,
            )
            .await;
        });
    }
}

async fn forward_stream(
    mut quic_send: SendStream,
    quic_recv: RecvStream,
    backend_addr: SocketAddr,
    connect_timeout: Duration,
    idle_timeout: Duration,
) {
    let tcp = match timeout(connect_timeout, TcpStream::connect(backend_addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            tracing::warn!(%backend_addr, error = %err, "failed to connect to local backend");
            let _ = quic_send.reset(VarInt::from_u32(4));
            return;
        }
        Err(_) => {
            tracing::warn!(%backend_addr, "timed out connecting to local backend");
            let _ = quic_send.reset(VarInt::from_u32(4));
            return;
        }
    };
    let _ = tcp.set_nodelay(true);
    if let Err(err) = relay_bidirectional(tcp, quic_send, quic_recv, idle_timeout).await {
        tracing::debug!(%backend_addr, error = %err, "origin relay ended with error");
    }
}
