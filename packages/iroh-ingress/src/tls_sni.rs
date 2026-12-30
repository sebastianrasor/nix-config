//! Zero-certificate TLS `ClientHello` SNI extraction backed by `rustls::server::Acceptor`.

use std::time::Duration;

use anyhow::bail;
use rustls::server::Acceptor;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Maximum raw TLS `ClientHello` bytes buffered before rejecting a connection.
pub const MAX_CLIENT_HELLO_BYTES: usize = 16 * 1024;

/// Read a TLS `ClientHello` from `stream` without terminating TLS, returning the
/// lowercased SNI hostname (if present) alongside the exact raw bytes read.
///
/// # Errors
/// Returns an error on timeout, EOF before a complete `ClientHello`, oversized
/// handshakes, or malformed TLS records.
pub async fn extract_sni_from_stream(
    stream: &mut TcpStream,
    deadline: Duration,
) -> anyhow::Result<(Option<String>, Vec<u8>)> {
    timeout(deadline, async {
        let mut acceptor = Acceptor::default();
        let mut raw_buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 4096];

        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                bail!("EOF before TLS ClientHello completed");
            }
            if raw_buf.len() + n > MAX_CLIENT_HELLO_BYTES {
                bail!("TLS ClientHello exceeded {MAX_CLIENT_HELLO_BYTES} bytes");
            }
            let received = &chunk[..n];
            raw_buf.extend_from_slice(received);

            // Loop until the entire chunk is consumed because rustls's deframer
            // caps individual read_tls calls at 4096 bytes.
            let mut slice = received;
            while !slice.is_empty() {
                let consumed = acceptor.read_tls(&mut slice)?;
                if let Some(accepted) = acceptor.accept().map_err(|(err, _alert)| err)? {
                    let sni = accepted
                        .client_hello()
                        .server_name()
                        .map(str::to_ascii_lowercase);
                    return Ok((sni, raw_buf));
                }
                if consumed == 0 {
                    bail!("rustls acceptor stalled before completing ClientHello");
                }
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out reading TLS ClientHello"))?
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;

    fn build_client_hello(sni: &str, pad_sessions_or_alpn: usize) -> Vec<u8> {
        #[expect(
            deprecated,
            reason = "test uses rustls ring provider matching production binary"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        if pad_sessions_or_alpn > 0 {
            config.alpn_protocols = (0..pad_sessions_or_alpn)
                .map(|i| format!("proto-{i:04}-{}", "x".repeat(200)).into_bytes())
                .collect();
        }
        let server_name = ServerName::try_from(sni.to_owned()).expect("server name");
        let mut client = ClientConnection::new(Arc::new(config), server_name).expect("client");
        let mut out = Vec::new();
        client.write_tls(&mut out).expect("write client hello");
        out
    }

    async fn roundtrip_chunks(
        hello: Vec<u8>,
        chunk_size: usize,
    ) -> anyhow::Result<(Option<String>, Vec<u8>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let expected = hello.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            extract_sni_from_stream(&mut stream, Duration::from_secs(2)).await
        });
        let mut client = TcpStream::connect(addr).await?;
        for part in hello.chunks(chunk_size) {
            client.write_all(part).await?;
        }
        client.shutdown().await?;
        let (sni, replayed) = server.await??;
        assert_eq!(replayed, expected);
        Ok((sni, replayed))
    }

    #[tokio::test]
    async fn extracts_normal_and_oversized_client_hello() {
        let small = build_client_hello("WWW.Example.COM", 0);
        let (sni, _) = roundtrip_chunks(small, 7)
            .await
            .expect("fragmented small hello");
        assert_eq!(sni.as_deref(), Some("www.example.com"));

        // Force a >4096-byte ClientHello to exercise the read_tls consumption loop.
        let large = build_client_hello("large.example.com", 25);
        assert!(
            large.len() > 4096,
            "expected >4096B hello, got {}",
            large.len()
        );
        let (sni, _) = roundtrip_chunks(large, 16384)
            .await
            .expect("single-write large hello");
        assert_eq!(sni.as_deref(), Some("large.example.com"));
    }

    #[tokio::test]
    async fn rejects_garbage_and_truncated_input() {
        assert!(
            roundtrip_chunks(b"GET / HTTP/1.1\r\n\r\n".to_vec(), 64)
                .await
                .is_err()
        );
        assert!(
            roundtrip_chunks(vec![0x16, 0x03, 0x01, 0x00, 0x40, 0x01], 64)
                .await
                .is_err()
        );
    }
}
