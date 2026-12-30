//! PROXY protocol v2 encoding and idle-bounded bidirectional stream relaying.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use iroh::endpoint::{RecvStream, SendStream};
use ppp::v2;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

const RELAY_BUFFER_BYTES: usize = 64 * 1024;

/// Encode a binary `HAProxy` PROXY protocol v2 header for a proxied TCP stream.
///
/// # Errors
/// Returns an error if `ppp` fails to build the header.
pub fn encode_proxy_v2(peer_addr: SocketAddr, local_addr: SocketAddr) -> anyhow::Result<Vec<u8>> {
    v2::Builder::with_addresses(
        v2::Version::Two | v2::Command::Proxy,
        v2::Protocol::Stream,
        (peer_addr, local_addr),
    )
    .build()
    .context("build PROXY protocol v2 header")
}

struct ActivityIo<T> {
    inner: T,
    epoch: Instant,
    last_active_ms: Arc<AtomicU64>,
}

impl<T> ActivityIo<T> {
    fn touch(&self) {
        let ms = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_active_ms.store(ms, Ordering::Relaxed);
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for ActivityIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            this.touch();
        }
        poll
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for ActivityIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = poll
            && n > 0
        {
            this.touch();
        }
        poll
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = poll
            && n > 0
        {
            this.touch();
        }
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// Relay bytes bidirectionally between a TCP socket and a QUIC stream pair,
/// terminating with `TimedOut` if neither direction transfers bytes within `idle_timeout`.
///
/// # Errors
/// Returns an I/O error if copying fails or the idle timeout expires.
pub async fn relay_bidirectional(
    tcp: TcpStream,
    quic_send: SendStream,
    quic_recv: RecvStream,
    idle_timeout: Duration,
) -> io::Result<(u64, u64)> {
    let epoch = Instant::now();
    let last_active_ms = Arc::new(AtomicU64::new(0));
    let mut client_io = ActivityIo {
        inner: tcp,
        epoch,
        last_active_ms: Arc::clone(&last_active_ms),
    };
    let mut tunnel_io = tokio::io::join(quic_recv, quic_send);

    let timeout_ms = u64::try_from(idle_timeout.as_millis()).unwrap_or(u64::MAX);
    let check_every = (idle_timeout / 2).clamp(Duration::from_millis(50), Duration::from_secs(15));
    let mut interval = tokio::time::interval(check_every);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;

    let copy_fut = tokio::io::copy_bidirectional_with_sizes(
        &mut client_io,
        &mut tunnel_io,
        RELAY_BUFFER_BYTES,
        RELAY_BUFFER_BYTES,
    );
    tokio::pin!(copy_fut);

    loop {
        tokio::select! {
            result = &mut copy_fut => return result,
            _ = interval.tick() => {
                let elapsed_ms = u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
                let idle_ms = elapsed_ms.saturating_sub(last_active_ms.load(Ordering::Relaxed));
                if idle_ms >= timeout_ms {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "relay idle timeout"));
                }
            }
        }
    }
}
