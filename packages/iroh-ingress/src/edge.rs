//! Edge server: HTTP `:80` redirects, TLS `:443` SNI routing, and origin QUIC hub.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use iroh::Endpoint;
use iroh::endpoint::{Connection, VarInt};
use iroh_base::{EndpointId, SecretKey};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{EdgeConfig, RoutingTable};
use crate::http_redirect::handle_http_connection;
use crate::proxy::{encode_proxy_v2, relay_bidirectional};
use crate::quic::{bind_edge_endpoint, bind_tcp_listener};
use crate::tls_sni::extract_sni_from_stream;

type OriginMap = Arc<RwLock<HashMap<EndpointId, Connection>>>;

/// Bound edge server ready to run until cancelled.
#[derive(Debug)]
pub struct EdgeServer {
    endpoint: Endpoint,
    http_listeners: Vec<TcpListener>,
    https_listeners: Vec<TcpListener>,
    http_addrs: Vec<SocketAddr>,
    https_addrs: Vec<SocketAddr>,
    routing_tx: watch::Sender<Arc<RoutingTable>>,
    active_origins: OriginMap,
    config_path: Option<PathBuf>,
    max_connections: usize,
    max_handshakes: usize,
    handshake_timeout: Duration,
    idle_timeout: Duration,
}

impl EdgeServer {
    /// Bind the edge QUIC endpoint and all configured HTTP/HTTPS TCP listeners.
    ///
    /// # Errors
    /// Returns an error if config validation or binding any socket fails.
    pub async fn bind(
        cfg: &EdgeConfig,
        secret_key: SecretKey,
        config_path: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let table = Arc::new(cfg.build_routing_table()?);
        let endpoint = bind_edge_endpoint(secret_key, cfg.quic_port).await?;

        let (http_listeners, http_addrs) = bind_listeners(&cfg.http_listen, "HTTP")?;
        let (tls_listeners, tls_addrs) = bind_listeners(&cfg.https_listen, "HTTPS")?;

        let (routing_tx, _) = watch::channel(table);
        Ok(Self {
            endpoint,
            http_listeners,
            https_listeners: tls_listeners,
            http_addrs,
            https_addrs: tls_addrs,
            routing_tx,
            active_origins: Arc::new(RwLock::new(HashMap::new())),
            config_path,
            max_connections: cfg.max_connections,
            max_handshakes: cfg.max_handshakes,
            handshake_timeout: cfg.handshake_timeout(),
            idle_timeout: cfg.idle_timeout(),
        })
    }

    /// Return the bound HTTP listener addresses.
    #[must_use]
    pub fn http_addrs(&self) -> &[SocketAddr] {
        &self.http_addrs
    }

    /// Return the bound HTTPS listener addresses.
    #[must_use]
    pub fn https_addrs(&self) -> &[SocketAddr] {
        &self.https_addrs
    }

    /// Return the bound QUIC socket addresses.
    #[must_use]
    pub fn quic_addrs(&self) -> Vec<SocketAddr> {
        self.endpoint.bound_sockets()
    }

    /// Return a cloned sender for live routing table updates (used by tests).
    #[must_use]
    pub fn routing_sender(&self) -> watch::Sender<Arc<RoutingTable>> {
        self.routing_tx.clone()
    }

    /// Serve HTTP, HTTPS, QUIC origin connections, and `SIGHUP` reloads until `shutdown` triggers.
    ///
    /// # Errors
    /// Currently infallible after binding; returns `Result` for uniform CLI startup handling.
    pub async fn run(self, shutdown: CancellationToken) -> anyhow::Result<()> {
        let tracker = TaskTracker::new();
        let conn_sem = Arc::new(Semaphore::new(self.max_connections));
        let hs_sem = Arc::new(Semaphore::new(self.max_handshakes));
        let routing_rx = self.routing_tx.subscribe();

        let quic_task = tokio::spawn(run_quic_accept_loop(
            self.endpoint.clone(),
            routing_rx.clone(),
            Arc::clone(&self.active_origins),
            self.handshake_timeout,
            tracker.clone(),
            shutdown.clone(),
        ));

        let mut listener_tasks =
            Vec::with_capacity(self.http_listeners.len() + self.https_listeners.len());
        for listener in self.http_listeners {
            listener_tasks.push(tokio::spawn(run_http_listener(
                listener,
                routing_rx.clone(),
                Arc::clone(&conn_sem),
                self.handshake_timeout,
                tracker.clone(),
                shutdown.clone(),
            )));
        }
        for listener in self.https_listeners {
            listener_tasks.push(tokio::spawn(run_https_listener(
                listener,
                routing_rx.clone(),
                Arc::clone(&self.active_origins),
                Arc::clone(&conn_sem),
                Arc::clone(&hs_sem),
                self.handshake_timeout,
                self.idle_timeout,
                tracker.clone(),
                shutdown.clone(),
            )));
        }

        let reload_task = self.config_path.map(|path| {
            tokio::spawn(run_reload_loop(
                path,
                self.routing_tx.clone(),
                Arc::clone(&self.active_origins),
                shutdown.clone(),
            ))
        });

        shutdown.cancelled().await;

        let _ = quic_task.await;
        for task in listener_tasks {
            let _ = task.await;
        }
        if let Some(task) = reload_task {
            let _ = task.await;
        }

        self.endpoint.close().await;
        tracker.close();
        let _ = timeout(Duration::from_secs(5), tracker.wait()).await;
        Ok(())
    }
}

fn bind_listeners(
    addrs: &[SocketAddr],
    label: &str,
) -> anyhow::Result<(Vec<TcpListener>, Vec<SocketAddr>)> {
    let mut listeners = Vec::with_capacity(addrs.len());
    let mut bound_addrs = Vec::with_capacity(addrs.len());
    for &addr in addrs {
        let listener = bind_tcp_listener(addr)?;
        let bound = listener
            .local_addr()
            .with_context(|| format!("read {label} listener addr"))?;
        bound_addrs.push(bound);
        listeners.push(listener);
    }
    Ok((listeners, bound_addrs))
}

async fn run_quic_accept_loop(
    endpoint: Endpoint,
    routing_rx: watch::Receiver<Arc<RoutingTable>>,
    active_origins: OriginMap,
    handshake_timeout: Duration,
    tracker: TaskTracker,
    shutdown: CancellationToken,
) {
    loop {
        let incoming = tokio::select! {
            () = shutdown.cancelled() => return,
            inc = endpoint.accept() => match inc {
                Some(inc) => inc,
                None => return,
            }
        };

        let routing_rx = routing_rx.clone();
        let active_origins = Arc::clone(&active_origins);
        let close_tracker = tracker.clone();
        tracker.spawn(async move {
            let accepting = match incoming.accept() {
                Ok(a) => a,
                Err(err) => {
                    tracing::debug!(error = %err, "rejected incoming QUIC connection");
                    return;
                }
            };
            let Ok(Ok(conn)) = timeout(handshake_timeout, accepting).await else {
                tracing::debug!("incoming QUIC handshake failed or timed out");
                return;
            };

            let remote_id = conn.remote_id();
            let origin_name = {
                let table = routing_rx.borrow();
                table.origin_name(remote_id).map(str::to_owned)
            };
            let Some(origin_name) = origin_name else {
                tracing::warn!(%remote_id, "closing unauthorized origin QUIC connection");
                conn.close(VarInt::from_u32(1), b"unauthorized");
                return;
            };

            let conn_id = conn.stable_id();
            let replaced = {
                let mut map = active_origins.write().await;
                map.insert(remote_id, conn.clone())
            };
            if let Some(old_conn) = replaced
                && old_conn.stable_id() != conn_id
            {
                old_conn.close(VarInt::from_u32(0), b"replaced");
            }

            tracing::info!(origin = %origin_name, %remote_id, conn_id, "origin connected");

            close_tracker.spawn(async move {
                let reason = conn.closed().await;
                let removed = {
                    let mut map = active_origins.write().await;
                    if map
                        .get(&remote_id)
                        .is_some_and(|cur| cur.stable_id() == conn_id)
                    {
                        map.remove(&remote_id);
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    tracing::info!(origin = %origin_name, %remote_id, conn_id, %reason, "origin disconnected");
                }
            });
        });
    }
}

async fn run_http_listener(
    listener: TcpListener,
    routing_rx: watch::Receiver<Arc<RoutingTable>>,
    conn_sem: Arc<Semaphore>,
    handshake_timeout: Duration,
    tracker: TaskTracker,
    shutdown: CancellationToken,
) {
    loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => return,
            res = listener.accept() => match res {
                Ok((stream, _)) => stream,
                Err(err) => {
                    tracing::warn!(error = %err, "HTTP accept error");
                    continue;
                }
            }
        };
        let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
            tracing::warn!("HTTP connection limit reached; dropping connection");
            drop(stream);
            continue;
        };
        let _ = stream.set_nodelay(true);
        let table = routing_rx.borrow().clone();
        tracker.spawn(async move {
            let _permit = permit;
            handle_http_connection(stream, &table, handshake_timeout).await;
        });
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "listener task explicitly receives its shared limits and channels"
)]
async fn run_https_listener(
    listener: TcpListener,
    routing_rx: watch::Receiver<Arc<RoutingTable>>,
    active_origins: OriginMap,
    conn_sem: Arc<Semaphore>,
    hs_sem: Arc<Semaphore>,
    handshake_timeout: Duration,
    idle_timeout: Duration,
    tracker: TaskTracker,
    shutdown: CancellationToken,
) {
    loop {
        let (stream, peer_addr) = tokio::select! {
            () = shutdown.cancelled() => return,
            res = listener.accept() => match res {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(error = %err, "HTTPS accept error");
                    continue;
                }
            }
        };
        let Ok(conn_permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
            tracing::warn!(%peer_addr, "HTTPS connection limit reached; dropping connection");
            drop(stream);
            continue;
        };
        let Ok(hs_permit) = Arc::clone(&hs_sem).try_acquire_owned() else {
            tracing::warn!(%peer_addr, "HTTPS handshake limit reached; dropping connection");
            drop(stream);
            continue;
        };
        let _ = stream.set_nodelay(true);
        let routing_rx = routing_rx.clone();
        let active_origins = Arc::clone(&active_origins);
        tracker.spawn(async move {
            let _conn_permit = conn_permit;
            handle_https_connection(
                stream,
                peer_addr,
                hs_permit,
                &routing_rx,
                &active_origins,
                handshake_timeout,
                idle_timeout,
            )
            .await;
        });
    }
}

async fn handle_https_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    hs_permit: tokio::sync::OwnedSemaphorePermit,
    routing_rx: &watch::Receiver<Arc<RoutingTable>>,
    active_origins: &OriginMap,
    handshake_timeout: Duration,
    idle_timeout: Duration,
) {
    let Ok(local_addr) = stream.local_addr() else {
        return;
    };

    let (sni, client_hello) = match extract_sni_from_stream(&mut stream, handshake_timeout).await {
        Ok(res) => res,
        Err(err) => {
            tracing::debug!(%peer_addr, error = format!("{err:#}"), "SNI preread failed");
            return;
        }
    };
    drop(hs_permit);

    let Some(sni) = sni else {
        tracing::debug!(%peer_addr, "closing TLS connection without SNI");
        return;
    };
    let origin_id = {
        let table = routing_rx.borrow();
        table.origin_for_domain(&sni)
    };
    let Some(origin_id) = origin_id else {
        tracing::debug!(%peer_addr, %sni, "closing TLS connection for unknown SNI");
        return;
    };

    let conn = { active_origins.read().await.get(&origin_id).cloned() };
    let Some(conn) = conn else {
        tracing::warn!(%peer_addr, %sni, %origin_id, "origin offline; closing TLS connection");
        return;
    };
    let conn_id = conn.stable_id();

    let proxy_header = match encode_proxy_v2(peer_addr, local_addr) {
        Ok(hdr) => hdr,
        Err(err) => {
            tracing::error!(%peer_addr, error = format!("{err:#}"), "failed to build PROXY v2 header");
            return;
        }
    };

    let (mut quic_send, quic_recv) = match timeout(handshake_timeout, conn.open_bi()).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::warn!(%peer_addr, %sni, %origin_id, error = %err, "failed to open QUIC stream to origin");
            evict_origin_if_matches(active_origins, origin_id, conn_id).await;
            return;
        }
        Err(_) => {
            tracing::warn!(%peer_addr, %sni, %origin_id, "timed out opening QUIC stream to origin");
            return;
        }
    };

    let mut initial_flight = Vec::with_capacity(proxy_header.len() + client_hello.len());
    initial_flight.extend_from_slice(&proxy_header);
    initial_flight.extend_from_slice(&client_hello);
    match timeout(handshake_timeout, quic_send.write_all(&initial_flight)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%peer_addr, %sni, %origin_id, error = %err, "failed sending initial TLS flight");
            return;
        }
        Err(_) => {
            tracing::warn!(%peer_addr, %sni, %origin_id, "timed out sending initial TLS flight");
            return;
        }
    }

    if let Err(err) = relay_bidirectional(stream, quic_send, quic_recv, idle_timeout).await {
        tracing::debug!(%peer_addr, %sni, error = %err, "HTTPS relay ended with error");
    }
}

async fn evict_origin_if_matches(
    active_origins: &OriginMap,
    origin_id: EndpointId,
    conn_id: usize,
) {
    let mut map = active_origins.write().await;
    if map
        .get(&origin_id)
        .is_some_and(|cur| cur.stable_id() == conn_id)
    {
        map.remove(&origin_id);
    }
}

async fn prune_unauthorized_origins(active_origins: &OriginMap, allowed: &HashSet<EndpointId>) {
    let mut evicted = Vec::new();
    {
        let mut map = active_origins.write().await;
        map.retain(|id, conn| {
            if allowed.contains(id) {
                true
            } else {
                evicted.push(conn.clone());
                false
            }
        });
    }
    for conn in evicted {
        tracing::info!(remote_id = %conn.remote_id(), "closing origin removed from routing table");
        conn.close(VarInt::from_u32(2), b"removed");
    }
}

#[cfg(unix)]
async fn run_reload_loop(
    config_path: PathBuf,
    routing_tx: watch::Sender<Arc<RoutingTable>>,
    active_origins: OriginMap,
    shutdown: CancellationToken,
) {
    use tokio::signal::unix::{SignalKind, signal};

    let Ok(mut sighup) = signal(SignalKind::hangup()) else {
        tracing::error!("failed to register SIGHUP handler");
        return;
    };

    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            sig = sighup.recv() => {
                if sig.is_none() {
                    return;
                }
                match EdgeConfig::load(&config_path).and_then(|cfg| cfg.build_routing_table()) {
                    Ok(new_table) => {
                        let allowed = new_table.allowed_origin_ids();
                        let _ = routing_tx.send(Arc::new(new_table));
                        prune_unauthorized_origins(&active_origins, &allowed).await;
                        tracing::info!(path = %config_path.display(), "reloaded edge routing table");
                    }
                    Err(err) => {
                        tracing::error!(
                            path = %config_path.display(),
                            error = format!("{err:#}"),
                            "failed to reload edge config; keeping previous routing table"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
async fn run_reload_loop(
    _config_path: PathBuf,
    _routing_tx: watch::Sender<Arc<RoutingTable>>,
    _active_origins: OriginMap,
    shutdown: CancellationToken,
) {
    shutdown.cancelled().await;
}
