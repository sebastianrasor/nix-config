//! Operational integrations: systemd `sd_notify` watchdog/readiness and local Unix status socket.

use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixDatagram, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::warn;

/// Counters of Tier-1 episode outcomes since daemon startup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier1Counts {
    pub ignore: u64,
    pub log_watch: u64,
    pub escalate: u64,
    pub suppressed_benign: u64,
    pub suppressed_inflight: u64,
    pub errors: u64,
}

/// Live runtime status snapshot served over the local Unix status socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub uptime_seconds: u64,
    pub ws_connected: bool,
    pub entity_count: usize,
    pub alias_count: usize,
    pub in_flight_tier2: usize,
    pub queued_episode_events: usize,
    pub tier1_counts: Tier1Counts,
    pub active_alerts: Vec<String>,
    pub active_clearances: Vec<String>,
    pub watchdog_active_cooldowns: usize,
}

impl fmt::Display for DaemonStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "ha-monitor status: ws={} uptime={}s entities={} aliases={} in_flight_tier2={}",
            if self.ws_connected {
                "connected"
            } else {
                "disconnected"
            },
            self.uptime_seconds,
            self.entity_count,
            self.alias_count,
            self.in_flight_tier2,
        )?;
        writeln!(
            f,
            "tier1: ignore={} log_watch={} escalate={} suppressed_benign={} suppressed_inflight={} errors={}",
            self.tier1_counts.ignore,
            self.tier1_counts.log_watch,
            self.tier1_counts.escalate,
            self.tier1_counts.suppressed_benign,
            self.tier1_counts.suppressed_inflight,
            self.tier1_counts.errors,
        )?;
        writeln!(
            f,
            "alerts={} clearances={} watchdog_cooldowns={} queued_events={}",
            self.active_alerts.len(),
            self.active_clearances.len(),
            self.watchdog_active_cooldowns,
            self.queued_episode_events,
        )?;
        if !self.active_alerts.is_empty() {
            writeln!(f, "active_alerts: {}", self.active_alerts.join(", "))?;
        }
        if !self.active_clearances.is_empty() {
            writeln!(f, "active_clearances:")?;
            for note in &self.active_clearances {
                writeln!(f, "  - {note}")?;
            }
        }
        Ok(())
    }
}

/// Live household snapshot + clearances queried by `ha-monitor audit` when the daemon is running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAuditContext {
    pub ws_connected: bool,
    pub entity_count: usize,
    pub context_summary: String,
    pub active_clearances: Vec<String>,
}

/// Request sent from the status socket listener to the state engine actor.
#[derive(Debug)]
pub enum StatusRequest {
    Status(oneshot::Sender<DaemonStatus>),
    AuditContext(oneshot::Sender<LiveAuditContext>),
}

/// Send a `sd_notify` datagram to `$NOTIFY_SOCKET` (no-op when not running under systemd).
pub fn sd_notify(payload: &str) {
    let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if socket_path.is_empty() {
        return;
    }
    let _ = sd_notify_to(&socket_path, payload);
}

/// Send a `sd_notify` datagram to an explicit filesystem socket path.
///
/// # Errors
///
/// Returns `std::io::Error` if binding an unbound Unix datagram socket or sending fails.
pub fn sd_notify_to(socket_path: impl AsRef<Path>, payload: &str) -> std::io::Result<()> {
    let sock = std::os::unix::net::UnixDatagram::unbound()?;
    sock.send_to(payload.as_bytes(), socket_path.as_ref())?;
    Ok(())
}

/// Compute the recommended systemd watchdog ping interval (half of `$WATCHDOG_USEC`).
#[must_use]
pub fn sd_watchdog_interval() -> Option<Duration> {
    if let Ok(pid_str) = std::env::var("WATCHDOG_PID")
        && let Ok(expected_pid) = pid_str.trim().parse::<u32>()
        && expected_pid != std::process::id()
    {
        return None;
    }
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.trim().parse().ok()?;
    if usec == 0 {
        return None;
    }
    Some(Duration::from_micros((usec / 2).max(1_000_000)))
}

/// Send an async `sd_notify` datagram if `$NOTIFY_SOCKET` is set.
pub async fn sd_notify_async(payload: &str) {
    let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if socket_path.is_empty() {
        return;
    }
    if let Ok(sock) = UnixDatagram::unbound() {
        let _ = sock.send_to(payload.as_bytes(), &socket_path).await;
    }
}

/// Serve read-only `status` and `audit` queries over a local Unix stream socket until `stop_rx`.
pub async fn serve_status_socket(
    socket_path: impl AsRef<Path>,
    req_tx: mpsc::Sender<StatusRequest>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let socket_path = socket_path.as_ref();
    if let Some(parent) = socket_path.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        warn!(
            "Failed to create status socket parent dir {}: {err}",
            parent.display()
        );
        return;
    }
    let _ = fs::remove_file(socket_path);
    let listener = match UnixListener::bind(socket_path) {
        Ok(l) => l,
        Err(err) => {
            warn!(
                "Failed to bind status socket {}: {err}",
                socket_path.display()
            );
            return;
        }
    };
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));

    while !*stop_rx.borrow() {
        let accepted = tokio::select! {
            _ = stop_rx.changed() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _)) = accepted else {
            continue;
        };
        let tx = req_tx.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle_client(stream, tx)).await;
        });
    }
    let _ = fs::remove_file(socket_path);
}

async fn handle_client(stream: UnixStream, req_tx: mpsc::Sender<StatusRequest>) {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    if buf_reader.read_line(&mut line).await.is_err() {
        return;
    }
    let response_json = if line.trim() == "audit" {
        let (tx, rx) = oneshot::channel();
        if req_tx.send(StatusRequest::AuditContext(tx)).await.is_err() {
            return;
        }
        let Ok(ctx) = rx.await else {
            return;
        };
        serde_json::to_string(&ctx).ok()
    } else {
        let (tx, rx) = oneshot::channel();
        if req_tx.send(StatusRequest::Status(tx)).await.is_err() {
            return;
        }
        let Ok(status) = rx.await else {
            return;
        };
        serde_json::to_string(&status).ok()
    };
    if let Some(mut body) = response_json {
        body.push('\n');
        let _ = writer.write_all(body.as_bytes()).await;
        let _ = writer.shutdown().await;
    }
}

async fn query_socket<T: serde::de::DeserializeOwned>(
    socket_path: &Path,
    command: &str,
    timeout: Duration,
) -> Result<T, std::io::Error> {
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(socket_path).await?;
        stream.write_all(format!("{command}\n").as_bytes()).await?;
        stream.shutdown().await?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        serde_json::from_str::<T>(line.trim())
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "status socket timed out"))?
}

/// Query [`DaemonStatus`] from a running `ha-monitor` daemon over its Unix socket.
///
/// # Errors
///
/// Returns `std::io::Error` if connecting, reading, or parsing fails.
pub async fn query_daemon_status(
    socket_path: impl AsRef<Path>,
) -> Result<DaemonStatus, std::io::Error> {
    query_socket(socket_path.as_ref(), "status", Duration::from_secs(2)).await
}

/// Query [`LiveAuditContext`] from a running `ha-monitor` daemon, returning `None` if unavailable.
pub async fn query_live_audit_context(socket_path: impl AsRef<Path>) -> Option<LiveAuditContext> {
    query_socket(socket_path.as_ref(), "audit", Duration::from_secs(1))
        .await
        .ok()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn sd_notify_to_delivers_datagram() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("notify.sock");
        let receiver = std::os::unix::net::UnixDatagram::bind(&sock_path).unwrap();
        sd_notify_to(sock_path.to_str().unwrap(), "READY=1\nSTATUS=ok").unwrap();
        let mut buf = [0u8; 64];
        let len = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..len], b"READY=1\nSTATUS=ok");
    }

    #[tokio::test]
    async fn status_socket_serves_status_and_audit_context() {
        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("ha-monitor.sock");
        let (req_tx, mut req_rx) = mpsc::channel(8);
        let (stop_tx, stop_rx) = watch::channel(false);

        let srv = tokio::spawn({
            let path = sock_path.clone();
            async move { serve_status_socket(&path, req_tx, stop_rx).await }
        });

        let responder = tokio::spawn(async move {
            while let Some(req) = req_rx.recv().await {
                match req {
                    StatusRequest::Status(reply) => {
                        let _ = reply.send(DaemonStatus {
                            uptime_seconds: 42,
                            ws_connected: true,
                            entity_count: 1200,
                            alias_count: 80,
                            in_flight_tier2: 1,
                            queued_episode_events: 0,
                            tier1_counts: Tier1Counts {
                                ignore: 10,
                                log_watch: 2,
                                escalate: 1,
                                suppressed_benign: 0,
                                suppressed_inflight: 0,
                                errors: 0,
                            },
                            active_alerts: vec!["fp_1".to_owned()],
                            active_clearances: vec!["fridge ok".to_owned()],
                            watchdog_active_cooldowns: 1,
                        });
                    }
                    StatusRequest::AuditContext(reply) => {
                        let _ = reply.send(LiveAuditContext {
                            ws_connected: true,
                            entity_count: 1200,
                            context_summary: "Household: sebastian=home".to_owned(),
                            active_clearances: vec!["fridge ok".to_owned()],
                        });
                    }
                }
            }
        });

        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let status = query_daemon_status(&sock_path).await.unwrap();
        assert!(status.ws_connected);
        assert_eq!(status.entity_count, 1200);
        assert_eq!(status.tier1_counts.ignore, 10);
        assert!(status.to_string().contains("entities=1200"));

        let audit = query_live_audit_context(&sock_path).await.unwrap();
        assert_eq!(audit.context_summary, "Household: sebastian=home");

        let _ = stop_tx.send(true);
        srv.await.unwrap();
        responder.await.unwrap();
        assert!(!sock_path.exists());
    }
}
