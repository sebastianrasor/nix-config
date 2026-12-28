//! Loopback HTTP binary-cache proxy tunneling NixOS NAR fetches over Iroh.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use deploy_protocol::frames::{read_frame, write_frame};
use deploy_protocol::{
    CacheMethod, CacheRequest, CacheResponseHead, PathKind, StreamKind, validate_cache_path,
};
use futures_util::Stream;
use iroh::endpoint::Connection;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

const OPEN_BI_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const READ_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_REQUESTS: usize = 32;

/// Classify an active Iroh connection's currently selected path.
#[must_use]
pub fn connection_path_kind(conn: &Connection) -> PathKind {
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

/// Handle to the running loopback Harmonia proxy HTTP server.
#[derive(Debug)]
pub struct CacheProxyHandle {
    pub addr: SocketAddr,
    conn_rx: watch::Receiver<Option<Connection>>,
    pub task: JoinHandle<()>,
}

impl CacheProxyHandle {
    /// Base HTTP URL to pass as a Nix substituter (e.g. `http://127.0.0.1:41234`).
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Current Nix substituter priority based on whether the Iroh path is direct or relayed.
    #[must_use]
    pub fn current_priority(&self) -> u16 {
        self.conn_rx
            .borrow()
            .as_ref()
            .map_or(PathKind::Unknown, connection_path_kind)
            .cache_priority()
    }
}

#[derive(Clone)]
struct ProxyState {
    conn_rx: watch::Receiver<Option<Connection>>,
    expected_host: Arc<str>,
    permits: Arc<Semaphore>,
}

struct PermitStream<S> {
    inner: Pin<Box<S>>,
    _permit: OwnedSemaphorePermit,
}

impl<S: Stream> Stream for PermitStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

struct IdleTimeoutStream<S> {
    inner: S,
    timeout: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
}

impl<S> IdleTimeoutStream<S> {
    fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            sleep: Box::pin(tokio::time::sleep(timeout)),
        }
    }
}

impl<S, T> Stream for IdleTimeoutStream<S>
where
    S: Stream<Item = std::io::Result<T>> + Unpin,
{
    type Item = std::io::Result<T>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                let deadline = tokio::time::Instant::now() + self.timeout;
                self.sleep.as_mut().reset(deadline);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(other) => Poll::Ready(other),
            Poll::Pending => match self.sleep.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Some(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "cache stream body chunk idle timeout",
                )))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

fn plain_error(status: StatusCode, msg: &'static str) -> Response {
    (status, msg).into_response()
}

fn validate_host_header(headers: &HeaderMap, expected_host: &str) -> Result<(), Response> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(first) = hosts.next() else {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "missing Host header\n",
        ));
    };
    if hosts.next().is_some() {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "multiple Host headers\n",
        ));
    }
    if first.to_str().ok() != Some(expected_host) {
        return Err(plain_error(StatusCode::FORBIDDEN, "invalid Host header\n"));
    }
    Ok(())
}

fn normalize_upstream_status(code: u16) -> Result<StatusCode, Response> {
    match StatusCode::from_u16(code) {
        Ok(status) if !status.is_informational() => Ok(status),
        _ => Err(plain_error(
            StatusCode::BAD_GATEWAY,
            "invalid upstream status\n",
        )),
    }
}

fn build_cache_response(
    status: StatusCode,
    content_type: Option<&str>,
    content_length: Option<u64>,
    method: CacheMethod,
    body: Body,
) -> Response {
    let omit_body_and_len = matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    let mut builder = Response::builder().status(status);
    if let Some(ct) = content_type
        && let Ok(val) = HeaderValue::from_str(ct)
    {
        builder = builder.header(header::CONTENT_TYPE, val);
    }
    if !omit_body_and_len
        && let Some(len) = content_length
        && let Ok(val) = HeaderValue::from_str(&len.to_string())
    {
        builder = builder.header(header::CONTENT_LENGTH, val);
    }
    let body = if omit_body_and_len || method == CacheMethod::Head {
        Body::empty()
    } else {
        body
    };
    builder
        .body(body)
        .unwrap_or_else(|_| plain_error(StatusCode::INTERNAL_SERVER_ERROR, "response error\n"))
}

async fn handle_cache_request(
    State(state): State<ProxyState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if let Err(resp) = validate_host_header(&headers, &state.expected_host) {
        return resp;
    }
    let cache_method = match method {
        Method::GET => CacheMethod::Get,
        Method::HEAD => CacheMethod::Head,
        _ => return plain_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n"),
    };
    if uri.authority().is_some() {
        return plain_error(StatusCode::BAD_REQUEST, "invalid cache URI\n");
    }
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| uri.path(), axum::http::uri::PathAndQuery::as_str);
    if validate_cache_path(path_and_query).is_err() {
        return if uri.query().is_some() {
            plain_error(StatusCode::BAD_REQUEST, "invalid cache URI\n")
        } else {
            plain_error(StatusCode::NOT_FOUND, "not found\n")
        };
    }
    let Ok(permit) = Arc::clone(&state.permits).try_acquire_owned() else {
        return plain_error(StatusCode::SERVICE_UNAVAILABLE, "cache proxy busy\n");
    };
    let Some(conn) = state.conn_rx.borrow().clone() else {
        return plain_error(StatusCode::SERVICE_UNAVAILABLE, "deploy server offline\n");
    };
    let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(OPEN_BI_TIMEOUT, conn.open_bi()).await
    else {
        return plain_error(StatusCode::BAD_GATEWAY, "failed to open cache stream\n");
    };
    let req = StreamKind::CacheProxy(CacheRequest {
        method: cache_method,
        path: path_and_query.to_owned(),
    });
    if !matches!(
        tokio::time::timeout(WRITE_FRAME_TIMEOUT, write_frame(&mut send, &req)).await,
        Ok(Ok(()))
    ) {
        return plain_error(StatusCode::BAD_GATEWAY, "failed to send cache request\n");
    }
    let _ = send.finish();

    let Ok(Ok(Some(head))) = tokio::time::timeout(
        READ_FRAME_TIMEOUT,
        read_frame::<_, CacheResponseHead>(&mut recv),
    )
    .await
    else {
        return plain_error(StatusCode::BAD_GATEWAY, "missing cache response header\n");
    };
    let status = match normalize_upstream_status(head.status) {
        Ok(status) => status,
        Err(resp) => return resp,
    };
    let body = if cache_method == CacheMethod::Head
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
    {
        drop(permit);
        Body::empty()
    } else {
        Body::from_stream(PermitStream {
            inner: Box::pin(IdleTimeoutStream::new(
                ReaderStream::new(recv),
                BODY_CHUNK_TIMEOUT,
            )),
            _permit: permit,
        })
    };
    build_cache_response(
        status,
        head.content_type.as_deref(),
        head.content_length,
        cache_method,
        body,
    )
}

/// Bind and spawn the loopback HTTP binary-cache proxy backed by `conn_rx`.
///
/// # Errors
/// Returns an error if binding `127.0.0.1:0` fails.
pub async fn start_cache_proxy(
    conn_rx: watch::Receiver<Option<Connection>>,
    shutdown: CancellationToken,
) -> anyhow::Result<CacheProxyHandle> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("bind loopback cache proxy")?;
    let addr = listener.local_addr().context("read cache proxy addr")?;
    let state = ProxyState {
        conn_rx: conn_rx.clone(),
        expected_host: Arc::from(addr.to_string()),
        permits: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
    };
    let app = Router::new()
        .fallback(handle_cache_request)
        .with_state(state);
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await;
    });
    Ok(CacheProxyHandle {
        addr,
        conn_rx,
        task,
    })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    #[test]
    fn upstream_1xx_maps_to_bad_gateway_and_204_304_omit_body_and_len() {
        for code in [100u16, 101, 103, 99, 1000] {
            let err = normalize_upstream_status(code).expect_err("must reject status");
            assert_eq!(err.status(), StatusCode::BAD_GATEWAY);
        }

        for status in [StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED] {
            let resp = build_cache_response(
                status,
                Some("text/plain"),
                Some(42),
                CacheMethod::Get,
                Body::from("should-not-appear"),
            );
            assert_eq!(resp.status(), status);
            assert!(resp.headers().get(header::CONTENT_LENGTH).is_none());
        }

        let ok = build_cache_response(
            StatusCode::OK,
            Some("text/plain"),
            Some(5),
            CacheMethod::Get,
            Body::from("hello"),
        );
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("5")
        );
    }

    async fn send_raw_get(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("connect proxy");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.expect("read");
        resp
    }

    #[tokio::test]
    async fn host_header_validation_over_http() {
        let (_tx, rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let proxy = start_cache_proxy(rx, shutdown.clone())
            .await
            .expect("start proxy");

        let wrong_host = send_raw_get(
            proxy.addr,
            "GET /nix-cache-info HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            wrong_host.starts_with("HTTP/1.1 403"),
            "expected 403, got {wrong_host:?}"
        );

        let dup_host = send_raw_get(
            proxy.addr,
            &format!(
                "GET /nix-cache-info HTTP/1.1\r\nHost: {}\r\nHost: {}\r\nConnection: close\r\n\r\n",
                proxy.addr, proxy.addr
            ),
        )
        .await;
        assert!(
            dup_host.starts_with("HTTP/1.1 400"),
            "expected 400, got {dup_host:?}"
        );

        let valid_host = send_raw_get(
            proxy.addr,
            &format!(
                "GET /nix-cache-info HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                proxy.addr
            ),
        )
        .await;
        assert!(
            valid_host.starts_with("HTTP/1.1 503"),
            "expected 503 when offline, got {valid_host:?}"
        );

        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), proxy.task)
            .await
            .expect("proxy shuts down");
    }

    #[tokio::test]
    async fn idle_timeout_stream_errors_on_stall_and_passes_active_chunks() {
        use futures_util::StreamExt;

        let (mut writer, reader) = tokio::io::duplex(64);
        let mut stream =
            IdleTimeoutStream::new(ReaderStream::new(reader), Duration::from_millis(80));

        writer.write_all(b"chunk-1").await.expect("write chunk");
        let first = stream.next().await.expect("first item").expect("first ok");
        assert_eq!(&first[..], b"chunk-1");

        // Keep writer open without sending anything; stream must time out instead of hanging.
        let err = stream
            .next()
            .await
            .expect("timeout item")
            .expect_err("must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        drop(writer);
    }
}
