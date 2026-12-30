//! Unified SNI-routing edge and origin ingress proxy over Iroh multipath QUIC.

pub mod bbr;
pub mod config;
pub mod edge;
pub mod http_redirect;
pub mod origin;
pub mod proxy;
pub mod quic;
pub mod tls_sni;

/// ALPN identifier negotiated between edge and origin Iroh endpoints.
pub const ALPN: &[u8] = b"sebastianrasor/iroh-ingress/1";
