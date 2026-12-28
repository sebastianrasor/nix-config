//! Operational integrations: systemd `sd_notify` watchdog/readiness and local Unix status socket.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions, TryLockError};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::SocketAddr as UnixSocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::warn;

const MAX_STATUS_CMD_BYTES: u64 = 1024;
const MAX_STATUS_RESP_BYTES: u64 = 256 * 1024;

/// Counters of Tier-1 episode outcomes since daemon startup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier1Counts {
    pub ignore: u64,
    pub log_watch: u64,
    #[serde(default)]
    pub watch_promoted: u64,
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
    #[serde(default)]
    pub pending_watches: usize,
    pub tier1_counts: Tier1Counts,
    pub active_alerts: Vec<String>,
    pub active_clearances: Vec<String>,
    pub watchdog_active_cooldowns: usize,
}

impl fmt::Display for DaemonStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ws = if self.ws_connected {
            "connected"
        } else {
            "disconnected"
        };
        let c = &self.tier1_counts;
        writeln!(
            f,
            "ha-monitor status: ws={ws} uptime={}s entities={} aliases={} in_flight_tier2={}\n\
             tier1: ignore={} log_watch={} watch_promoted={} escalate={} suppressed_benign={} suppressed_inflight={} errors={}\n\
             alerts={} clearances={} pending_watches={} watchdog_cooldowns={} queued_events={}",
            self.uptime_seconds,
            self.entity_count,
            self.alias_count,
            self.in_flight_tier2,
            c.ignore,
            c.log_watch,
            c.watch_promoted,
            c.escalate,
            c.suppressed_benign,
            c.suppressed_inflight,
            c.errors,
            self.active_alerts.len(),
            self.active_clearances.len(),
            self.pending_watches,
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
    #[serde(default)]
    pub valid_entities: BTreeSet<String>,
}

/// Request sent from the status socket listener to the state engine actor.
#[derive(Debug)]
pub enum StatusRequest {
    Status(oneshot::Sender<DaemonStatus>),
    AuditContext(oneshot::Sender<LiveAuditContext>),
}

fn parse_notify_addr(raw: &str) -> std::io::Result<UnixSocketAddr> {
    raw.strip_prefix('@').map_or_else(
        || UnixSocketAddr::from_pathname(raw),
        |name| UnixSocketAddr::from_abstract_name(name.as_bytes()),
    )
}

/// Send a `sd_notify` datagram to an explicit filesystem or `@abstract` socket address.
///
/// # Errors
///
/// Returns `std::io::Error` if binding an unbound Unix datagram socket, parsing the address,
/// or sending fails.
pub fn sd_notify_to(socket_path: impl AsRef<Path>, payload: &str) -> std::io::Result<()> {
    let raw = socket_path.as_ref().to_string_lossy();
    let addr = parse_notify_addr(&raw)?;
    let sock = std::os::unix::net::UnixDatagram::unbound()?;
    sock.send_to_addr(payload.as_bytes(), &addr)?;
    Ok(())
}

/// Compute the watchdog ping interval (half of `usec`, clamped only to >= 1µs).
#[must_use]
pub const fn watchdog_interval_from_usec(usec: u64) -> Option<Duration> {
    if usec == 0 {
        return None;
    }
    let half = usec / 2;
    Some(Duration::from_micros(if half == 0 { 1 } else { half }))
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
    watchdog_interval_from_usec(usec)
}

/// Send an async `sd_notify` datagram if `$NOTIFY_SOCKET` is set.
pub async fn sd_notify_async(payload: &str) {
    let Ok(socket_path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if socket_path.is_empty() {
        return;
    }
    let payload = payload.to_owned();
    let res = (|| -> std::io::Result<()> {
        let addr = parse_notify_addr(&socket_path)?;
        let sock = std::os::unix::net::UnixDatagram::unbound()?;
        sock.set_nonblocking(true)?;
        sock.send_to_addr(payload.as_bytes(), &addr)?;
        Ok(())
    })();
    if let Err(err) = res {
        warn!(socket = %socket_path, error = %err, "Failed to send sd_notify datagram");
    }
}

fn socket_lock_path(socket_path: &Path) -> PathBuf {
    let name = socket_path.file_name().map_or_else(
        || "ha-monitor.sock".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    socket_path.with_file_name(format!(".{name}.lock"))
}

/// Serve read-only `status` and `audit` queries over a local Unix stream socket until `stop_rx`.
pub async fn serve_status_socket(
    socket_path: impl AsRef<Path>,
    req_tx: mpsc::Sender<StatusRequest>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let socket_path = socket_path.as_ref();
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        if let Err(err) = DirBuilder::new().recursive(true).mode(0o700).create(parent) {
            warn!(
                path = %parent.display(),
                error = %err,
                "Failed to create status socket parent directory"
            );
            return;
        }
        if let Err(err) = fs::set_permissions(parent, fs::Permissions::from_mode(0o700)) {
            warn!(
                path = %parent.display(),
                error = %err,
                "Failed to restrict status socket parent directory permissions"
            );
            return;
        }
    }
    let lock_file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(socket_lock_path(socket_path))
    {
        Ok(f) => f,
        Err(err) => {
            warn!(
                path = %socket_path.display(),
                error = %err,
                "Failed to open status socket lock file"
            );
            return;
        }
    };
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            warn!(
                path = %socket_path.display(),
                "Another ha-monitor instance holds the status socket lock"
            );
            return;
        }
        Err(TryLockError::Error(err)) => {
            warn!(
                path = %socket_path.display(),
                error = %err,
                "Failed to lock status socket"
            );
            return;
        }
    }
    let _ = fs::remove_file(socket_path);
    let listener = match UnixListener::bind(socket_path) {
        Ok(l) => l,
        Err(err) => {
            warn!(
                path = %socket_path.display(),
                error = %err,
                "Failed to bind status socket"
            );
            return;
        }
    };
    if let Err(err) = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600)) {
        warn!(
            path = %socket_path.display(),
            error = %err,
            "Failed to set status socket permissions to 0600"
        );
        let _ = fs::remove_file(socket_path);
        return;
    }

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
    drop(lock_file);
}

async fn read_bounded_line(
    reader: impl tokio::io::AsyncRead + Unpin,
    max_bytes: u64,
) -> std::io::Result<String> {
    let mut line = String::new();
    let read = BufReader::new(reader)
        .take(max_bytes)
        .read_line(&mut line)
        .await?;
    if u64::try_from(read).unwrap_or(u64::MAX) >= max_bytes && !line.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "status socket line exceeded maximum length",
        ));
    }
    Ok(line)
}

async fn request_json<T: serde::Serialize>(
    req_tx: &mpsc::Sender<StatusRequest>,
    make_req: impl FnOnce(oneshot::Sender<T>) -> StatusRequest,
) -> Option<String> {
    let (tx, rx) = oneshot::channel();
    req_tx.send(make_req(tx)).await.ok()?;
    serde_json::to_string(&rx.await.ok()?).ok()
}

async fn handle_client(stream: UnixStream, req_tx: mpsc::Sender<StatusRequest>) {
    let (reader, mut writer) = stream.into_split();
    let Ok(line) = read_bounded_line(reader, MAX_STATUS_CMD_BYTES).await else {
        let _ = writer
            .write_all(b"{\"error\":\"command too long or invalid\"}\n")
            .await;
        let _ = writer.shutdown().await;
        return;
    };
    let response_json = match line.trim() {
        "status" => request_json(&req_tx, StatusRequest::Status).await,
        "audit" => request_json(&req_tx, StatusRequest::AuditContext).await,
        _ => Some("{\"error\":\"unknown command\"}".to_owned()),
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
        let line = read_bounded_line(&mut stream, MAX_STATUS_RESP_BYTES).await?;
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
        sd_notify_to(&sock_path, "READY=1\nSTATUS=ok").unwrap();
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
                            pending_watches: 1,
                            tier1_counts: Tier1Counts {
                                ignore: 10,
                                log_watch: 2,
                                watch_promoted: 1,
                                escalate: 1,
                                ..Tier1Counts::default()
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
                            valid_entities: BTreeSet::new(),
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

    #[test]
    fn watchdog_interval_and_abstract_notify_socket() {
        assert_eq!(watchdog_interval_from_usec(0), None);
        assert_eq!(
            watchdog_interval_from_usec(500_000),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            watchdog_interval_from_usec(1),
            Some(Duration::from_micros(1))
        );

        let abstract_name = format!("ha-monitor-test-{}", std::process::id());
        let addr = UnixSocketAddr::from_abstract_name(abstract_name.as_bytes()).unwrap();
        let receiver = std::os::unix::net::UnixDatagram::bind_addr(&addr).unwrap();
        sd_notify_to(format!("@{abstract_name}"), "WATCHDOG=1").unwrap();
        let mut buf = [0u8; 32];
        let len = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..len], b"WATCHDOG=1");
    }

    #[tokio::test]
    async fn status_socket_enforces_perms_lock_bounds_and_rejects_unknown_cmd() {
        let tmp = tempdir().unwrap();
        let sock_dir = tmp.path().join("secure");
        let sock_path = sock_dir.join("ha-monitor.sock");
        let (req_tx, _req_rx) = mpsc::channel(4);
        let (stop_tx, stop_rx) = watch::channel(false);

        let srv = tokio::spawn({
            let path = sock_path.clone();
            let tx = req_tx.clone();
            async move { serve_status_socket(&path, tx, stop_rx).await }
        });
        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Second server refuses to clobber the locked socket.
        let (_stop2_tx, stop2_rx) = watch::channel(false);
        serve_status_socket(&sock_path, req_tx, stop2_rx).await;
        assert!(sock_path.exists());

        // Unknown command returns JSON error rather than status.
        let mut stream = UnixStream::connect(&sock_path).await.unwrap();
        stream.write_all(b"bogus\n").await.unwrap();
        stream.shutdown().await.unwrap();
        let resp = read_bounded_line(&mut stream, 1024).await.unwrap();
        assert!(resp.contains("unknown command"));

        // Oversized command without newline is rejected cleanly.
        let mut big_stream = UnixStream::connect(&sock_path).await.unwrap();
        big_stream.write_all(&vec![b'a'; 2048]).await.unwrap();
        big_stream.shutdown().await.unwrap();
        let big_resp = read_bounded_line(&mut big_stream, 1024).await.unwrap();
        assert!(big_resp.contains("too long"));

        let _ = stop_tx.send(true);
        srv.await.unwrap();
    }
}
