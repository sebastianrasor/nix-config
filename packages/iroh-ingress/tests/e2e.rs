//! End-to-end loopback tests for `iroh-ingress` edge and origin servers.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use iroh::Endpoint;
use iroh::endpoint::presets;
use iroh_base::{EndpointAddr, SecretKey, TransportAddr};
use iroh_ingress::ALPN;
use iroh_ingress::config::{EdgeConfig, OriginConfig, OriginPeerConfig};
use iroh_ingress::edge::EdgeServer;
use iroh_ingress::origin::run_origin;
use iroh_ingress::quic::build_transport_config;
use ppp::{HeaderResult, PartialResult};
use rcgen::generate_simple_self_signed;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        #[expect(
            deprecated,
            reason = "test uses rustls ring provider matching production binary"
        )]
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_configs(domain: &str) -> (TlsAcceptor, TlsConnector) {
    let certified = generate_simple_self_signed(vec![domain.to_owned()]).expect("self-signed cert");
    let cert_der = CertificateDer::from(certified.cert);
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    #[expect(
        deprecated,
        reason = "test uses rustls ring provider matching production binary"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let server_cfg = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .expect("server versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("server config");

    let mut client_cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("client versions")
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    client_cfg
        .dangerous()
        .set_certificate_verifier(Arc::new(AcceptAnyCert));

    (
        TlsAcceptor::from(Arc::new(server_cfg)),
        TlsConnector::from(Arc::new(client_cfg)),
    )
}

async fn spawn_backend(
    acceptor: TlsAcceptor,
    payload: Vec<u8>,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Receiver<(ppp::v2::Version, ppp::v2::Addresses)>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("backend bind");
    let addr = listener.local_addr().expect("backend addr");
    let (hdr_tx, hdr_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("backend accept");
        let mut buf = vec![0u8; 256];
        let mut used = 0usize;
        let (hdr_len, version, addresses) = loop {
            let n = stream.read(&mut buf[used..]).await.expect("read header");
            assert!(n > 0, "EOF before PROXY header");
            used += n;
            match HeaderResult::parse(&buf[..used]) {
                HeaderResult::V2(Ok(hdr)) => break (hdr.len(), hdr.version, hdr.addresses),
                HeaderResult::V2(Err(err)) if err.is_incomplete() => {}
                other => panic!("unexpected header: {other:?}"),
            }
        };
        let _ = hdr_tx.send((version, addresses));
        // Replay any TLS bytes coalesced with the PROXY v2 header.
        let leftover = buf[hdr_len..used].to_vec();
        let prefixed = PrefixedStream {
            prefix: leftover,
            pos: 0,
            inner: stream,
        };
        let mut tls = acceptor.accept(prefixed).await.expect("backend tls accept");
        tls.write_all(&payload).await.expect("write payload");
        tls.shutdown().await.expect("tls shutdown");
    });
    (addr, hdr_rx)
}

struct PrefixedStream {
    prefix: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl tokio::io::AsyncRead for PrefixedStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.prefix.len() {
            let avail = &this.prefix[this.pos..];
            let take = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..take]);
            this.pos += take;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for PrefixedStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

async fn verify_http_and_rejections(
    http_addr: SocketAddr,
    tls_addr: SocketAddr,
    quic_addr: SocketAddr,
    edge_id: iroh_base::EndpointId,
    domain: &str,
    connector: &TlsConnector,
) {
    let mut http_ok = TcpStream::connect(http_addr).await.expect("http connect");
    http_ok
        .write_all(format!("GET /hello?x=1 HTTP/1.1\r\nHost: {domain}\r\n\r\n").as_bytes())
        .await
        .expect("http write");
    let mut resp = String::new();
    http_ok.read_to_string(&mut resp).await.expect("http read");
    assert!(resp.starts_with("HTTP/1.1 301 Moved Permanently\r\n"));
    assert!(resp.contains(&format!("Location: https://{domain}/hello?x=1\r\n")));

    let mut http_bad = TcpStream::connect(http_addr)
        .await
        .expect("http bad connect");
    http_bad
        .write_all(b"GET / HTTP/1.1\r\nHost: unknown.example\r\n\r\n")
        .await
        .expect("http bad write");
    let mut empty = Vec::new();
    http_bad
        .read_to_end(&mut empty)
        .await
        .expect("http bad read");
    assert_eq!(empty, [] as [u8; 0]);

    let tcp_bad = TcpStream::connect(tls_addr)
        .await
        .expect("https bad connect");
    let bad_name = ServerName::try_from("unknown.example".to_owned()).expect("bad sni");
    assert!(connector.connect(bad_name, tcp_bad).await.is_err());

    let rogue_ep = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .transport_config(build_transport_config().expect("transport config"))
        .bind()
        .await
        .expect("rogue bind");
    let rogue_addr = EndpointAddr::from_parts(edge_id, [TransportAddr::Ip(quic_addr)]);
    let rogue_conn = rogue_ep
        .connect(rogue_addr, ALPN)
        .await
        .expect("rogue handshake");
    let close_reason = tokio::time::timeout(Duration::from_secs(3), rogue_conn.closed())
        .await
        .expect("rogue connection closed by edge");
    assert!(
        close_reason.to_string().contains("unauthorized"),
        "got {close_reason}"
    );
    rogue_ep.close().await;
}

#[tokio::test]
async fn end_to_end_tls_proxy_redirect_auth_and_live_reload() {
    #[expect(
        deprecated,
        reason = "test uses rustls ring provider matching production binary"
    )]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let domain = "www.example.test";
    let (acceptor, connector) = tls_configs(domain);
    let payload: Vec<u8> = (0u32..(2 * 1024 * 1024))
        .map(|i| u8::try_from(i % 251).expect("mod 251 fits in u8"))
        .collect();
    let (backend_addr, hdr_rx) = spawn_backend(acceptor, payload.clone()).await;

    let edge_secret = SecretKey::generate();
    let edge_id = edge_secret.public();
    let origin_secret = SecretKey::generate();
    let origin_id = origin_secret.public();

    let edge_cfg = EdgeConfig {
        http_listen: vec!["127.0.0.1:0".parse().expect("addr")],
        https_listen: vec!["127.0.0.1:0".parse().expect("addr")],
        quic_port: 0,
        max_connections: 64,
        max_handshakes: 16,
        handshake_timeout_ms: 3000,
        idle_timeout_secs: 30,
        origins: vec![OriginPeerConfig {
            name: "origin".to_owned(),
            endpoint_id: origin_id,
            domains: vec![domain.to_owned()],
        }],
    };
    let server = EdgeServer::bind(&edge_cfg, edge_secret, None)
        .await
        .expect("bind edge");
    let http_addr = server.http_addrs()[0];
    let tls_addr = server.https_addrs()[0];
    let quic_addr = server
        .quic_addrs()
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .expect("ipv4 quic addr");
    let routing_tx = server.routing_sender();

    let shutdown = CancellationToken::new();
    let edge_task = tokio::spawn(server.run(shutdown.clone()));

    let origin_cfg = OriginConfig {
        edge_endpoint_id: edge_id,
        edge_endpoint: format!("127.0.0.1:{}", quic_addr.port()),
        backend_addr,
        backend_connect_timeout_ms: 3000,
        max_connections: 64,
        idle_timeout_secs: 30,
    };
    let origin_task = tokio::spawn(run_origin(
        origin_cfg,
        origin_secret,
        shutdown.clone(),
        false,
    ));

    let mut tls_stream = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let tcp = TcpStream::connect(tls_addr).await.expect("connect https");
            let server_name = ServerName::try_from(domain.to_owned()).expect("sni");
            match connector.connect(server_name, tcp).await {
                Ok(s) => return s,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    })
    .await
    .expect("origin connected and served TLS");

    let mut received = Vec::with_capacity(payload.len());
    tls_stream
        .read_to_end(&mut received)
        .await
        .expect("read 2 MiB payload");
    assert_eq!(received.len(), payload.len());
    assert_eq!(received, payload);

    let (version, addresses) = hdr_rx.await.expect("received PROXY v2 header");
    assert_eq!(version, ppp::v2::Version::Two);
    assert!(matches!(
        addresses,
        ppp::v2::Addresses::IPv4(addrs) if addrs.destination_port == tls_addr.port()
    ));

    verify_http_and_rejections(http_addr, tls_addr, quic_addr, edge_id, domain, &connector).await;

    let mut updated_cfg = edge_cfg;
    updated_cfg.origins[0].domains = vec!["other.example.test".to_owned()];
    let _ = routing_tx.send(Arc::new(
        updated_cfg.build_routing_table().expect("updated table"),
    ));
    let tcp_removed = TcpStream::connect(tls_addr)
        .await
        .expect("https removed connect");
    let old_name = ServerName::try_from(domain.to_owned()).expect("old sni");
    assert!(connector.connect(old_name, tcp_removed).await.is_err());

    shutdown.cancel();
    edge_task.await.expect("edge join").expect("edge exit");
    origin_task
        .await
        .expect("origin join")
        .expect("origin exit");
}
