//! Iroh multipath QUIC (`BBRv3`) endpoint and dual-stack TCP listener builders.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use iroh::Endpoint;
use iroh::endpoint::{BindOpts, QuicTransportConfig, VarInt, presets};
use iroh_base::SecretKey;
use noq_proto::congestion::Bbr3Config;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;

use crate::ALPN;

const MAX_CONCURRENT_BIDI_STREAMS: u32 = 2048;
const STREAM_RECEIVE_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
const CONNECTION_WINDOW_BYTES: u32 = 32 * 1024 * 1024;
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const TCP_BACKLOG: i32 = 1024;

/// Build a multipath QUIC transport config using `BBRv3` instead of loss-based CUBIC.
///
/// # Errors
/// Returns an error if the idle timeout exceeds QUIC's `VarInt` representation.
pub fn build_transport_config() -> anyhow::Result<QuicTransportConfig> {
    let idle_timeout = IDLE_TIMEOUT
        .try_into()
        .context("convert idle timeout to QUIC IdleTimeout")?;
    Ok(QuicTransportConfig::builder()
        .congestion_controller_factory(Arc::new(Bbr3Config::default()))
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW_BYTES))
        .receive_window(VarInt::from_u32(CONNECTION_WINDOW_BYTES))
        .send_window(u64::from(CONNECTION_WINDOW_BYTES))
        .keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .default_path_keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .default_path_max_idle_timeout(IDLE_TIMEOUT)
        .max_idle_timeout(Some(idle_timeout))
        .build())
}

/// Bind an edge Iroh endpoint with relays/address-lookup disabled on `quic_port`.
///
/// # Errors
/// Returns an error if transport configuration or socket binding fails.
pub async fn bind_edge_endpoint(secret_key: SecretKey, quic_port: u16) -> anyhow::Result<Endpoint> {
    Endpoint::builder(presets::Minimal)
        .secret_key(secret_key)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(build_transport_config()?)
        .clear_ip_transports()
        .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, quic_port))
        .context("configure IPv4 QUIC bind address")?
        .bind_addr_with_opts(
            SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, quic_port, 0, 0),
            BindOpts::default().set_is_required(false),
        )
        .context("configure IPv6 QUIC bind address")?
        .bind()
        .await
        .context("bind edge Iroh endpoint")
}

/// Bind an origin Iroh endpoint with relays/address-lookup disabled on ephemeral ports.
///
/// # Errors
/// Returns an error if transport configuration or socket binding fails.
pub async fn bind_origin_endpoint(secret_key: SecretKey) -> anyhow::Result<Endpoint> {
    Endpoint::builder(presets::Minimal)
        .secret_key(secret_key)
        .transport_config(build_transport_config()?)
        .clear_ip_transports()
        .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .context("configure IPv4 QUIC bind address")?
        .bind_addr_with_opts(
            SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            BindOpts::default().set_is_required(false),
        )
        .context("configure IPv6 QUIC bind address")?
        .bind()
        .await
        .context("bind origin Iroh endpoint")
}

/// Bind a TCP listener with `IPV6_V6ONLY` enabled on IPv6 sockets so `0.0.0.0`
/// and `[::]` listeners coexist cleanly without IPv4-mapped addresses.
///
/// # Errors
/// Returns an error if socket creation, option setting, binding, or listening fails.
pub fn bind_tcp_listener(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))
        .with_context(|| format!("create TCP socket for {addr}"))?;
    if addr.is_ipv6() {
        socket
            .set_only_v6(true)
            .with_context(|| format!("enable IPV6_V6ONLY on {addr}"))?;
    }
    socket
        .set_reuse_address(true)
        .with_context(|| format!("enable SO_REUSEADDR on {addr}"))?;
    socket
        .set_nonblocking(true)
        .with_context(|| format!("set nonblocking on {addr}"))?;
    socket
        .bind(&addr.into())
        .with_context(|| format!("bind TCP socket to {addr}"))?;
    socket
        .listen(TCP_BACKLOG)
        .with_context(|| format!("listen on TCP socket {addr}"))?;
    TcpListener::from_std(socket.into()).with_context(|| format!("wrap TCP listener {addr}"))
}
