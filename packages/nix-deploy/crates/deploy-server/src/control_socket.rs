//! Unix domain socket control server powering `deploy notify`, `status`, `retry`, `rollback`, and `logs`.

use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{ControlEvent, ControlRequest};
use serde::Serialize;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::github::GitHubApi;
use crate::notify::{GitCommitVerifier, HttpHydraFetcher, NotifyConfig, run_notify};
use crate::orchestrator::Orchestrator;
use crate::store::Store;

const MAX_CONTROL_CLIENTS: usize = 32;
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Keep raw chunks well under `MAX_FRAME_BYTES` (1 MiB) even with JSON control-char escaping.
const LOG_STREAM_CHUNK_BYTES: usize = 128 * 1024;
const NOTIFY_LINE_CHANNEL_CAPACITY: usize = 256;

async fn write_control_frame<T: Serialize + Sync>(stream: &mut UnixStream, value: &T) -> bool {
    matches!(
        tokio::time::timeout(CONTROL_WRITE_TIMEOUT, write_frame(stream, value)).await,
        Ok(Ok(()))
    )
}

#[derive(Debug, Clone, Copy)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

fn bind_control_socket(path: &Path) -> anyhow::Result<(UnixListener, SocketIdentity)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o750)
        .create(parent)
        .with_context(|| format!("create socket dir {}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("control socket path must have a valid UTF-8 filename")?;
    let tmp_path = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);
    let listener = UnixListener::bind(&tmp_path)
        .with_context(|| format!("bind temp control socket {}", tmp_path.display()))?;
    if let Err(err) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o660)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("chmod 0660 {}", tmp_path.display()));
    }
    let meta = match std::fs::symlink_metadata(&tmp_path) {
        Ok(m) => m,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).with_context(|| format!("stat {}", tmp_path.display()));
        }
    };
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("rename control socket {}", path.display()));
    }
    Ok((
        listener,
        SocketIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        },
    ))
}

fn remove_socket_if_matches(path: &Path, expected: SocketIdentity) {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_socket()
        && meta.dev() == expected.dev
        && meta.ino() == expected.ino
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Bind a mode-`0660` Unix socket at `path` and spawn the control listener loop.
///
/// # Errors
/// Returns an error if creating the directory, binding, or setting permissions fails.
pub fn start_control_socket<G: GitHubApi>(
    path: &Path,
    orch: Orchestrator<G>,
    notify_cfg: Arc<NotifyConfig>,
    shutdown: CancellationToken,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let (listener, sock_id) = bind_control_socket(path)?;
    let sock_path = path.to_path_buf();
    let client_sem = Arc::new(Semaphore::new(MAX_CONTROL_CLIENTS));
    let clients = TaskTracker::new();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&client_sem).try_acquire_owned() else {
                            tracing::warn!("control socket client limit reached; dropping connection");
                            continue;
                        };
                        let o = orch.clone();
                        let n = Arc::clone(&notify_cfg);
                        let s = shutdown.clone();
                        clients.spawn(async move {
                            let _permit = permit;
                            handle_client(stream, o, n, s).await;
                        });
                    }
                    Err(err) => tracing::warn!(error = %err, "control socket accept failed"),
                }
            }
        }
        clients.close();
        if tokio::time::timeout(CONTROL_SHUTDOWN_TIMEOUT, clients.wait())
            .await
            .is_err()
        {
            tracing::warn!("timed out waiting for control socket clients to finish");
        }
        remove_socket_if_matches(&sock_path, sock_id);
    });
    Ok(task)
}

async fn handle_client<G: GitHubApi>(
    mut stream: UnixStream,
    orch: Orchestrator<G>,
    notify_cfg: Arc<NotifyConfig>,
    shutdown: CancellationToken,
) {
    let req = tokio::select! {
        () = shutdown.cancelled() => return,
        res = tokio::time::timeout(CONTROL_READ_TIMEOUT, read_frame::<_, ControlRequest>(&mut stream)) => match res {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => return,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "control socket request read error");
                return;
            }
            Err(_) => {
                tracing::debug!("control socket request read timed out");
                return;
            }
        }
    };
    let (mut stream, event) = match req {
        ControlRequest::Notify {
            hydra_json,
            runlog_uuid,
        } => handle_notify(stream, &orch, &notify_cfg, &hydra_json, runlog_uuid).await,
        other => {
            let result = dispatch_request(&mut stream, &orch, other, shutdown).await;
            let event = match result {
                Ok(exit_code) => ControlEvent::Done { exit_code },
                Err(err) => ControlEvent::Error {
                    message: format!("{err:#}"),
                },
            };
            (stream, event)
        }
    };
    let _ = write_control_frame(&mut stream, &event).await;
}

async fn dispatch_request<G: GitHubApi>(
    stream: &mut UnixStream,
    orch: &Orchestrator<G>,
    req: ControlRequest,
    shutdown: CancellationToken,
) -> anyhow::Result<i32> {
    match req {
        ControlRequest::Status => {
            let hosts = orch.status_snapshot().await?;
            let _ = write_control_frame(stream, &ControlEvent::StatusSnapshot { hosts }).await;
            Ok(0)
        }
        ControlRequest::Retry { host } => {
            let dep = orch.retry_host(&host).await?;
            let _ = write_control_frame(
                stream,
                &ControlEvent::LogLine {
                    stderr: false,
                    line: format!(
                        "Queued forced retry #{}: {} -> {}",
                        dep.id, dep.host, dep.store_path
                    ),
                },
            )
            .await;
            Ok(0)
        }
        ControlRequest::Rollback { host } => {
            let dep = orch.rollback_host(&host).await?;
            let host_owned = dep.host.clone();
            let forensic = orch
                .store
                .run(move |s| s.latest_forensic_snapshot_for_host(&host_owned))
                .await
                .ok()
                .flatten();
            let forensic_note = forensic.map_or_else(String::new, |snap| {
                format!("; latest forensic snapshot: {snap}")
            });
            let _ = write_control_frame(
                stream,
                &ControlEvent::LogLine {
                    stderr: false,
                    line: format!(
                        "Queued rollback #{} for {} (configuration only; mutable state untouched{forensic_note})",
                        dep.id, dep.host
                    ),
                },
            )
            .await;
            Ok(0)
        }
        ControlRequest::Logs {
            host,
            deployment_id,
            follow,
        } => handle_logs(stream, orch, &host, deployment_id, follow, shutdown).await,
        ControlRequest::Notify { .. } => unreachable!("handled in handle_client"),
    }
}

async fn handle_notify<G: GitHubApi>(
    stream: UnixStream,
    orch: &Orchestrator<G>,
    notify_cfg: &NotifyConfig,
    hydra_json: &str,
    runlog_uuid: Option<String>,
) -> (UnixStream, ControlEvent) {
    let fetcher = match HttpHydraFetcher::new() {
        Ok(f) => f,
        Err(err) => {
            return (
                stream,
                ControlEvent::Error {
                    message: format!("{err:#}"),
                },
            );
        }
    };
    let (line_tx, mut line_rx) = mpsc::channel::<(bool, String)>(NOTIFY_LINE_CHANNEL_CAPACITY);
    let writer = tokio::spawn(async move {
        let mut s = stream;
        let mut open = true;
        while let Some((stderr, line)) = line_rx.recv().await {
            if open && !write_control_frame(&mut s, &ControlEvent::LogLine { stderr, line }).await {
                open = false;
            }
        }
        s
    });
    let res = {
        let tx_out = line_tx.clone();
        let emit_out = move |msg: &str| {
            let _ = tx_out.try_send((false, msg.to_owned()));
        };
        let tx_err = line_tx.clone();
        let emit_err = move |msg: &str| {
            let _ = tx_err.try_send((true, msg.to_owned()));
        };
        drop(line_tx);
        run_notify(
            notify_cfg,
            crate::notify::NotifyInput {
                hydra_json,
                runlog_uuid,
            },
            orch,
            &fetcher,
            &GitCommitVerifier,
            &emit_out,
            &emit_err,
        )
        .await
    };
    let stream = writer.await.expect("notify log writer panicked");
    let event = match res {
        Ok(exit_code) => ControlEvent::Done { exit_code },
        Err(err) => ControlEvent::Error {
            message: format!("{err:#}"),
        },
    };
    (stream, event)
}

async fn write_log_chunked(stream: &mut UnixStream, text: &str) -> bool {
    let mut start = 0;
    while start < text.len() {
        let end =
            text.floor_char_boundary(start.saturating_add(LOG_STREAM_CHUNK_BYTES).min(text.len()));
        if end == start {
            break;
        }
        if !write_control_frame(
            stream,
            &ControlEvent::LogChunk {
                text: text[start..end].to_owned(),
            },
        )
        .await
        {
            return false;
        }
        start = end;
    }
    true
}

async fn drain_new_from_db(
    stream: &mut UnixStream,
    store: &Store,
    deployment_id: u64,
    last_seq: &mut Option<u64>,
) -> bool {
    let after = *last_seq;
    let chunks = match store
        .run(move |s| s.get_log_chunks_after(deployment_id, after))
        .await
    {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(deployment_id, error = %format!("{err:#}"), "failed to read log chunks from SQLite");
            return true;
        }
    };
    for (seq, text) in chunks {
        if !text.is_empty() && !write_log_chunked(stream, &text).await {
            return false;
        }
        *last_seq = Some(seq);
    }
    true
}

async fn handle_logs<G: GitHubApi>(
    stream: &mut UnixStream,
    orch: &Orchestrator<G>,
    host: &str,
    deployment_id: Option<u64>,
    follow: bool,
    shutdown: CancellationToken,
) -> anyhow::Result<i32> {
    let host_owned = host.to_owned();
    let dep = orch
        .store
        .run(move |s| {
            deployment_id.map_or_else(
                || s.latest_deployment_for_host(&host_owned),
                |id| s.get_deployment(id),
            )
        })
        .await?;
    let Some(dep) = dep else {
        anyhow::bail!("no deployment found for {host}");
    };
    if dep.host != host {
        anyhow::bail!("deployment {} does not belong to {host}", dep.id);
    }
    let mut rx = orch.log_tx.subscribe();
    let mut last_seq: Option<u64> = None;
    if !drain_new_from_db(stream, &orch.store, dep.id, &mut last_seq).await {
        return Ok(0);
    }
    if !follow || dep.phase.is_terminal() {
        return Ok(0);
    }
    let mut poll = tokio::time::interval(Duration::from_secs(2));
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    poll.tick().await;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            recv = rx.recv() => match recv {
                Ok((id, seq, text)) if id == dep.id => {
                    if last_seq.is_none_or(|prev| seq > prev) {
                        if !text.is_empty() && !write_log_chunked(stream, &text).await {
                            break;
                        }
                        last_seq = Some(seq);
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !drain_new_from_db(stream, &orch.store, dep.id, &mut last_seq).await {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = poll.tick() => {
                let dep_id = dep.id;
                if let Ok(Some(cur)) = orch.store.run(move |s| s.get_deployment(dep_id)).await
                    && cur.phase.is_terminal()
                {
                    let _ = drain_new_from_db(stream, &orch.store, dep.id, &mut last_seq).await;
                    break;
                }
            }
        }
    }
    Ok(0)
}
