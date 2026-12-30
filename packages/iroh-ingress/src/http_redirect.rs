//! Plaintext HTTP `:80` HTTPS-redirect handler with silent close for unknown hosts.

use std::time::Duration;

use http::uri::{Authority, PathAndQuery};
use httparse::{EMPTY_HEADER, Request, Status};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::config::RoutingTable;

/// Maximum buffered HTTP request header bytes before silently closing.
pub const MAX_HTTP_HEADER_BYTES: usize = 8192;
const MAX_HTTP_HEADERS: usize = 64;

/// Decision produced after inspecting buffered HTTP request bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectAction {
    NeedMore,
    SilentClose,
    Redirect(String),
}

/// Inspect buffered HTTP/1.x request bytes and decide whether to read more,
/// silently close, or emit a `301 Moved Permanently` redirect to HTTPS.
#[must_use]
pub fn decide_http_redirect(buf: &[u8], table: &RoutingTable) -> RedirectAction {
    let mut headers = [EMPTY_HEADER; MAX_HTTP_HEADERS];
    let mut req = Request::new(&mut headers);
    match req.parse(buf) {
        Ok(Status::Partial) => {
            if buf.len() >= MAX_HTTP_HEADER_BYTES {
                RedirectAction::SilentClose
            } else {
                RedirectAction::NeedMore
            }
        }
        Err(_) => RedirectAction::SilentClose,
        Ok(Status::Complete(_)) => {
            let mut host_iter = req
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case("host"));
            let (Some(host_header), None) = (host_iter.next(), host_iter.next()) else {
                return RedirectAction::SilentClose;
            };
            let Ok(host_raw) = std::str::from_utf8(host_header.value) else {
                return RedirectAction::SilentClose;
            };
            let Ok(authority) = host_raw.parse::<Authority>() else {
                return RedirectAction::SilentClose;
            };
            if authority.as_str().contains('@') {
                return RedirectAction::SilentClose;
            }
            let host = authority.host().to_ascii_lowercase();
            if !table.has_domain(&host) {
                return RedirectAction::SilentClose;
            }
            let Some(raw_path) = req.path else {
                return RedirectAction::SilentClose;
            };
            let target = if raw_path == "*" {
                "/"
            } else if raw_path.starts_with('/') && raw_path.parse::<PathAndQuery>().is_ok() {
                raw_path
            } else {
                return RedirectAction::SilentClose;
            };
            RedirectAction::Redirect(format!(
                "HTTP/1.1 301 Moved Permanently\r\nLocation: https://{host}{target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ))
        }
    }
}

/// Serve a single plaintext HTTP connection: redirect allowed hosts to HTTPS
/// or drop the connection silently with zero bytes written.
pub async fn handle_http_connection(
    mut stream: TcpStream,
    table: &RoutingTable,
    deadline: Duration,
) {
    let action = timeout(deadline, async {
        let mut buf = [0u8; MAX_HTTP_HEADER_BYTES];
        let mut used = 0usize;
        loop {
            if used == buf.len() {
                return RedirectAction::SilentClose;
            }
            let Ok(n) = stream.read(&mut buf[used..]).await else {
                return RedirectAction::SilentClose;
            };
            if n == 0 {
                return RedirectAction::SilentClose;
            }
            used += n;
            match decide_http_redirect(&buf[..used], table) {
                RedirectAction::NeedMore => {}
                other => return other,
            }
        }
    })
    .await;

    if let Ok(RedirectAction::Redirect(response)) = action {
        let _ = timeout(deadline, async {
            stream.write_all(response.as_bytes()).await?;
            stream.shutdown().await
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use iroh_base::SecretKey;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::config::{EdgeConfig, OriginPeerConfig};

    fn sample_table() -> RoutingTable {
        EdgeConfig {
            http_listen: vec!["127.0.0.1:0".parse().expect("addr")],
            https_listen: vec!["127.0.0.1:0".parse().expect("addr")],
            quic_port: 0,
            max_connections: 8,
            max_handshakes: 4,
            handshake_timeout_ms: 1000,
            idle_timeout_secs: 60,
            origins: vec![OriginPeerConfig {
                name: "origin".to_owned(),
                endpoint_id: SecretKey::generate().public(),
                domains: vec!["www.example.com".to_owned()],
            }],
        }
        .build_routing_table()
        .expect("valid routing table")
    }

    #[test]
    fn redirect_decisions_cover_valid_and_adversarial_inputs() {
        let table = sample_table();

        let ok = decide_http_redirect(
            b"GET /hello?a=1 HTTP/1.1\r\nHost: WWW.EXAMPLE.COM:80\r\n\r\n",
            &table,
        );
        assert_eq!(
            ok,
            RedirectAction::Redirect(
                "HTTP/1.1 301 Moved Permanently\r\nLocation: https://www.example.com/hello?a=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            )
        );

        let star = decide_http_redirect(
            b"OPTIONS * HTTP/1.1\r\nHost: www.example.com\r\n\r\n",
            &table,
        );
        assert!(
            matches!(star, RedirectAction::Redirect(ref r) if r.contains("Location: https://www.example.com/\r\n"))
        );

        assert_eq!(
            decide_http_redirect(b"GET / HTTP/1.1\r\nHost: evil.example\r\n\r\n", &table),
            RedirectAction::SilentClose
        );
        assert_eq!(
            decide_http_redirect(
                b"GET / HTTP/1.1\r\nHost: www.example.com\r\nHost: www.example.com\r\n\r\n",
                &table
            ),
            RedirectAction::SilentClose
        );
        assert_eq!(
            decide_http_redirect(
                b"GET http://www.example.com/ HTTP/1.1\r\nHost: www.example.com\r\n\r\n",
                &table
            ),
            RedirectAction::SilentClose
        );
        assert_eq!(
            decide_http_redirect(b"\x16\x03\x01garbage\r\n\r\n", &table),
            RedirectAction::SilentClose
        );
        assert_eq!(
            decide_http_redirect(b"GET / HTTP/1.1\r\n", &table),
            RedirectAction::NeedMore
        );
        assert_eq!(
            decide_http_redirect(&vec![b'A'; MAX_HTTP_HEADER_BYTES], &table),
            RedirectAction::SilentClose
        );
    }

    #[tokio::test]
    async fn byte_by_byte_http_request_redirects() {
        let table = sample_table();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            handle_http_connection(stream, &table, Duration::from_secs(2)).await;
        });

        let mut client = TcpStream::connect(addr).await.expect("connect");
        for byte in b"GET /test?x=2 HTTP/1.1\r\nHost: www.example.com\r\n\r\n" {
            client.write_all(&[*byte]).await.expect("write byte");
        }
        let mut resp = String::new();
        client.read_to_string(&mut resp).await.expect("read resp");
        server.await.expect("server task");
        assert!(resp.starts_with("HTTP/1.1 301 Moved Permanently\r\n"));
        assert!(resp.contains("Location: https://www.example.com/test?x=2\r\n"));
    }
}
