mod message;
mod smtp;

use std::{
    collections::HashMap,
    fmt::Write as _,
    future::{Future, ready},
    net::{IpAddr, Ipv6Addr, SocketAddr},
    num::{NonZeroU32, NonZeroU64},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{ConnectInfo, FromRequestParts, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, header::ORIGIN, request::Parts},
    response::{IntoResponse, Response},
    routing::any,
};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter, clock::Clock};
use hickory_resolver::{
    TokioResolver,
    config::{GOOGLE, ResolveHosts, ResolverConfig},
    net::{NetError, runtime::TokioRuntimeProvider},
    proto::rr::Name,
};
use lettre::{
    Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::Mailbox,
};
use serviceconf::ServiceConf;
use tokio::sync::Semaphore;

use self::message::{ParseError, Submission};

const DEFAULT_FROM_ADDRESS: &str = "noreply@www.sebastianrasor.com";
#[cfg(not(any(debug_assertions, test)))]
const DEFAULT_ALLOWED_ORIGINS: &str = "https://www.sebastianrasor.com";
#[cfg(any(debug_assertions, test))]
const DEFAULT_ALLOWED_ORIGINS: &str =
    "https://www.sebastianrasor.com,http://localhost:2002,http://127.0.0.1:2002";
#[cfg(any(debug_assertions, test))]
const DEFAULT_SMTP_URL: &str = "smtp://noreply:password1@localhost:1025";
#[cfg(any(debug_assertions, test))]
const DEFAULT_TO_MAILBOX: &str = "Sebastian Rasor <sebastian@test>";

// Bounds global in-flight SMTP WebSocket tasks across all visitors.
const MAX_CONCURRENT_WS: usize = 32;
// Prevents a single IP/prefix from exhausting all global WebSocket permits.
const MAX_CONCURRENT_WS_PER_IP: usize = 4;
const RATE_LIMIT_GC_THRESHOLD: usize = 1024;
const RATE_LIMIT_GC_INTERVAL_SECS: u64 = 60;
const GC_NEVER_RAN: u64 = u64::MAX;

type SmtpSender = AsyncSmtpTransport<Tokio1Executor>;

fn format_error_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let _ = write!(out, ": {cause}");
        source = cause.source();
    }
    out
}

#[derive(Debug, thiserror::Error)]
#[error("allowed origins must not be empty")]
struct EmptyAllowedOrigins;

#[derive(Debug, Clone)]
struct AllowedOrigins(Vec<String>);

impl std::str::FromStr for AllowedOrigins {
    type Err = EmptyAllowedOrigins;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let origins: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        if origins.is_empty() {
            return Err(EmptyAllowedOrigins);
        }
        Ok(Self(origins))
    }
}

impl AllowedOrigins {
    fn allows(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(ORIGIN).iter();
        match (origins.next(), origins.next()) {
            (None, _) => true,
            (Some(value), None) => value.to_str().is_ok_and(|origin| {
                self.0
                    .iter()
                    .any(|allowed| origin.eq_ignore_ascii_case(allowed))
            }),
            (Some(_), Some(_)) => false,
        }
    }
}

fn default_allowed_origins() -> AllowedOrigins {
    DEFAULT_ALLOWED_ORIGINS
        .parse()
        .expect("static allowed origins are valid")
}

fn default_from_address() -> Address {
    DEFAULT_FROM_ADDRESS
        .parse()
        .expect("static address is valid")
}

#[cfg(any(debug_assertions, test))]
fn default_sender() -> SmtpSender {
    parse_smtp_url(DEFAULT_SMTP_URL).expect("static SMTP URL is valid")
}

#[cfg(any(debug_assertions, test))]
fn default_to_mailbox() -> Mailbox {
    DEFAULT_TO_MAILBOX.parse().expect("static mailbox is valid")
}

fn parse_smtp_url(url: &str) -> Result<SmtpSender, lettre::transport::smtp::Error> {
    SmtpSender::from_url(url).map(|b| b.timeout(Some(Duration::from_secs(15))).build())
}

#[derive(ServiceConf)]
#[conf(prefix = "WWW_")]
pub struct Config {
    #[conf(from_file, default = default_from_address())]
    from_address: Address,
    #[conf(default = default_allowed_origins())]
    allowed_origins: AllowedOrigins,
    #[conf(
        name = "SMTP_CONNECTION_URL",
        from_file,
        deserializer = "parse_smtp_url"
    )]
    #[cfg_attr(any(debug_assertions, test), conf(default = default_sender()))]
    sender: SmtpSender,
    #[conf(from_file)]
    #[cfg_attr(any(debug_assertions, test), conf(default = default_to_mailbox()))]
    to_mailbox: Mailbox,
}

#[cfg(test)]
impl Default for Config {
    fn default() -> Self {
        Self {
            from_address: default_from_address(),
            allowed_origins: default_allowed_origins(),
            sender: default_sender(),
            to_mailbox: default_to_mailbox(),
        }
    }
}

const fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << 64))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ClientIp(IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = StatusCode;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let res = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.ip().to_canonical())
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
            .and_then(|peer| {
                if !peer.is_loopback() {
                    return Ok(peer);
                }
                let mut real_ip = parts.headers.get_all("x-real-ip").iter();
                match (real_ip.next(), real_ip.next()) {
                    (Some(v), None) => v
                        .to_str()
                        .ok()
                        .and_then(|s| s.trim().parse::<IpAddr>().ok())
                        .ok_or(StatusCode::BAD_REQUEST),
                    (Some(_), Some(_)) => Err(StatusCode::BAD_REQUEST),
                    (None, _) => Ok(peer),
                }
            });
        ready(res.map(|ip| Self(normalize_ip(ip))))
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Invalid(#[from] ParseError),
    #[error("Too many messages sent recently. Please try again in {0}s.")]
    RateLimited(NonZeroU64),
    #[error("Unable to verify sender email domain via DNS. Please try again later.")]
    Dns(#[source] NetError),
    #[error("The server was unable to complete your request. Please try again later.")]
    Smtp(#[from] lettre::transport::smtp::Error),
}

trait MailBackend: Send + Sync + 'static {
    fn verify_mx(&self, fqdn: Name) -> impl Future<Output = Result<(), Error>> + Send;
    fn send(&self, message: Message) -> impl Future<Output = Result<(), Error>> + Send;
}

struct LiveBackend {
    resolver: TokioResolver,
    sender: SmtpSender,
}

impl MailBackend for LiveBackend {
    async fn verify_mx(&self, fqdn: Name) -> Result<(), Error> {
        message::verify_mx(fqdn, &self.resolver).await
    }

    async fn send(&self, message: Message) -> Result<(), Error> {
        self.sender.send(message).await.inspect_err(|err| {
            tracing::error!(error = %format_error_chain(err), "failed to process mail submission");
        })?;
        Ok(())
    }
}

struct PerIpPermit {
    counts: Arc<Mutex<HashMap<ClientIp, usize>>>,
    ip: ClientIp,
}

impl PerIpPermit {
    fn try_acquire(
        counts: &Arc<Mutex<HashMap<ClientIp, usize>>>,
        ip: ClientIp,
        max: usize,
    ) -> Option<Self> {
        let mut guard = counts.lock().expect("per-IP permit mutex poisoned");
        let count = guard.entry(ip).or_insert(0);
        if *count >= max {
            return None;
        }
        *count += 1;
        drop(guard);
        Some(Self {
            counts: Arc::clone(counts),
            ip,
        })
    }
}

impl Drop for PerIpPermit {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.counts.lock()
            && let Some(count) = guard.get_mut(&self.ip)
        {
            *count -= 1;
            if *count == 0 {
                guard.remove(&self.ip);
            }
        }
    }
}

struct ContactStateInner<B> {
    from_address: Address,
    to_mailbox: Mailbox,
    allowed_origins: AllowedOrigins,
    backend: B,
    limiter: DefaultKeyedRateLimiter<ClientIp>,
    started_at: Instant,
    last_gc_secs: AtomicU64,
    ws_slots: Arc<Semaphore>,
    active_ws_per_ip: Arc<Mutex<HashMap<ClientIp, usize>>>,
    max_ws_per_ip: usize,
}

struct ContactState<B>(Arc<ContactStateInner<B>>);

impl<B> Clone for ContactState<B> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

pub fn app(config: Config) -> Result<Router, NetError> {
    let mut resolver_builder = match TokioResolver::builder_tokio() {
        Ok(builder) => builder,
        Err(err) => {
            tracing::warn!(
                error = %format_error_chain(&err),
                "failed to load system DNS config; falling back to Google DNS"
            );
            TokioResolver::builder_with_config(
                ResolverConfig::udp_and_tcp(&GOOGLE),
                TokioRuntimeProvider::default(),
            )
        }
    };
    resolver_builder.options_mut().timeout = Duration::from_secs(5);
    resolver_builder.options_mut().attempts = 1;
    resolver_builder.options_mut().use_hosts_file = ResolveHosts::Never;

    let backend = LiveBackend {
        resolver: resolver_builder.build()?,
        sender: config.sender,
    };
    Ok(app_with_backend(
        config.from_address,
        config.to_mailbox,
        config.allowed_origins,
        backend,
        MAX_CONCURRENT_WS,
        MAX_CONCURRENT_WS_PER_IP,
    ))
}

fn app_with_backend<B: MailBackend>(
    from_address: Address,
    to_mailbox: Mailbox,
    allowed_origins: AllowedOrigins,
    backend: B,
    max_concurrent_ws: usize,
    max_ws_per_ip: usize,
) -> Router {
    let quota = Quota::per_hour(const { NonZeroU32::new(12).unwrap() })
        .allow_burst(const { NonZeroU32::new(2).unwrap() });
    let state = ContactState(Arc::new(ContactStateInner {
        from_address,
        to_mailbox,
        allowed_origins,
        backend,
        limiter: RateLimiter::keyed(quota),
        started_at: Instant::now(),
        last_gc_secs: AtomicU64::new(GC_NEVER_RAN),
        ws_slots: Arc::new(Semaphore::new(max_concurrent_ws)),
        active_ws_per_ip: Arc::new(Mutex::new(HashMap::new())),
        max_ws_per_ip,
    }));

    Router::new()
        .route("/contact", any(ws_contact::<B>))
        .with_state(state)
}

async fn ws_contact<B: MailBackend>(
    State(state): State<ContactState<B>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    client_ip: ClientIp,
) -> Response {
    if !state.0.allowed_origins.allows(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(ip_permit) =
        PerIpPermit::try_acquire(&state.0.active_ws_per_ip, client_ip, state.0.max_ws_per_ip)
    else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let Ok(permit) = Arc::clone(&state.0.ws_slots).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(smtp::MAX_WS_FRAME_BYTES)
        .max_frame_size(smtp::MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _ip_permit = ip_permit;
            let _permit = permit;
            smtp::serve(socket, state, client_ip).await;
        })
        .into_response()
}

fn maybe_gc_limiter<B>(state: &ContactStateInner<B>) {
    if state.limiter.len() <= RATE_LIMIT_GC_THRESHOLD {
        return;
    }
    let now_secs = state.started_at.elapsed().as_secs();
    let last = state.last_gc_secs.load(Ordering::Relaxed);
    let due = last == GC_NEVER_RAN || now_secs.saturating_sub(last) >= RATE_LIMIT_GC_INTERVAL_SECS;
    if due
        && state
            .last_gc_secs
            .compare_exchange(last, now_secs, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        state.limiter.retain_recent();
        state.limiter.shrink_to_fit();
    }
}

async fn deliver<B: MailBackend>(
    state: &ContactState<B>,
    client_ip: ClientIp,
    raw_msg: &[u8],
) -> Result<(), Error> {
    let submission = Submission::parse(raw_msg)?;
    let inner = &state.0;

    maybe_gc_limiter(inner);
    inner.limiter.check_key(&client_ip).map_err(|not_until| {
        let wait = not_until.wait_time_from(inner.limiter.clock().now());
        let secs = wait
            .as_secs()
            .saturating_add(u64::from(wait.subsec_nanos() > 0));
        Error::RateLimited(NonZeroU64::new(secs).unwrap_or(NonZeroU64::MIN))
    })?;

    inner.backend.verify_mx(submission.fqdn().clone()).await?;
    let message = submission.into_message(inner.from_address.clone(), inner.to_mailbox.clone());
    inner.backend.send(message).await
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::Request;
    use axum_test::{TestServer, WsMessage as TestWsMessage};
    use bytes::Bytes;
    use lettre::message::{Mailboxes, header};

    use super::*;

    #[derive(Clone, Default)]
    struct FakeBackend {
        dns_mode: DnsMode,
        fail_send: bool,
        sent: Arc<Mutex<Vec<Message>>>,
    }

    #[derive(Clone, Copy, Default)]
    enum DnsMode {
        #[default]
        Ok,
        NoMx,
        Error,
    }

    impl MailBackend for FakeBackend {
        fn verify_mx(&self, _fqdn: Name) -> impl Future<Output = Result<(), Error>> + Send {
            ready(match self.dns_mode {
                DnsMode::Ok => Ok(()),
                DnsMode::NoMx => Err(ParseError::InvalidEmail.into()),
                DnsMode::Error => Err(Error::Dns(
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout").into(),
                )),
            })
        }

        fn send(&self, message: Message) -> impl Future<Output = Result<(), Error>> + Send {
            if self.fail_send {
                let err = SmtpSender::from_url("not-a-url").err().unwrap();
                return ready(Err(err.into()));
            }
            self.sent.lock().unwrap().push(message);
            ready(Ok(()))
        }
    }

    fn extract_client_ip(
        peer: Option<SocketAddr>,
        real_ips: &[&str],
    ) -> Result<ClientIp, StatusCode> {
        let mut builder = Request::builder().uri("/contact");
        for ip in real_ips {
            builder = builder.header("x-real-ip", *ip);
        }
        let mut req = builder.body(()).unwrap();
        if let Some(addr) = peer {
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        let (mut parts, ()) = req.into_parts();
        let fut = ClientIp::from_request_parts(&mut parts, &());
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(fut)
    }

    #[test]
    fn client_ip_enforces_proxy_trust_and_ipv6_prefix_masking() {
        let loopback: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let v4_mapped_loopback: SocketAddr = "[::ffff:127.0.0.1]:40000".parse().unwrap();
        let remote: SocketAddr = "198.51.100.10:40000".parse().unwrap();

        assert_eq!(
            extract_client_ip(Some(loopback), &["203.0.113.5"]).unwrap(),
            ClientIp("203.0.113.5".parse().unwrap())
        );
        assert_eq!(
            extract_client_ip(Some(v4_mapped_loopback), &["203.0.113.6"]).unwrap(),
            ClientIp("203.0.113.6".parse().unwrap())
        );
        assert_eq!(
            extract_client_ip(Some(loopback), &[]).unwrap(),
            ClientIp("127.0.0.1".parse().unwrap())
        );
        assert_eq!(
            extract_client_ip(Some(loopback), &["not-an-ip"]).unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            extract_client_ip(Some(loopback), &["203.0.113.1", "203.0.113.2"]).unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        // Non-loopback peers ignore spoofed x-real-ip headers.
        assert_eq!(
            extract_client_ip(Some(remote), &["203.0.113.99"]).unwrap(),
            ClientIp("198.51.100.10".parse().unwrap())
        );
        assert_eq!(
            extract_client_ip(Some(remote), &["not-an-ip"]).unwrap(),
            ClientIp("198.51.100.10".parse().unwrap())
        );
        // Missing ConnectInfo fails closed.
        assert_eq!(
            extract_client_ip(None, &["203.0.113.5"]).unwrap_err(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        // IPv6 addresses in the same /64 share a rate-limit bucket.
        let a = extract_client_ip(Some(loopback), &["2001:db8:1:2::1"]).unwrap();
        let b = extract_client_ip(Some(loopback), &["2001:db8:1:2:ffff::99"]).unwrap();
        let c = extract_client_ip(Some(loopback), &["2001:db8:1:3::1"]).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, ClientIp("2001:db8:1:2::".parse().unwrap()));
        assert_ne!(a, c);
    }

    async fn send_message_over_ws(
        server: &TestServer,
        real_ip: &str,
        body: &'static [u8],
    ) -> String {
        let mut ws = server
            .get_websocket("/contact")
            .add_header("x-real-ip", real_ip)
            .await
            .into_websocket()
            .await;
        let _ = ws.receive_bytes().await;
        ws.send_message(TestWsMessage::Binary(Bytes::from_static(
            b"EHLO localhost\r\nMAIL FROM:<root@www>\r\nRCPT TO:<sebastian@www.sebastianrasor.com>\r\nDATA\r\n",
        )))
        .await;
        let _ = ws.receive_bytes().await;
        ws.send_message(TestWsMessage::Binary(Bytes::from_static(body)))
            .await;
        let reply = String::from_utf8(ws.receive_bytes().await.into()).unwrap();
        ws.close().await;
        reply
    }

    #[tokio::test]
    async fn delivers_valid_submission_and_rate_limits_ipv6_prefix() {
        let backend = FakeBackend::default();
        let router = app_with_backend(
            default_from_address(),
            default_to_mailbox(),
            default_allowed_origins(),
            backend.clone(),
            MAX_CONCURRENT_WS,
            MAX_CONCURRENT_WS_PER_IP,
        );
        let server = TestServer::new(router.into_make_service_with_connect_info::<SocketAddr>());

        let raw = b"From: Jane <jane@google.com>\r\nSubject: Hi\r\n\r\nHello there!\r\n.\r\n";
        assert_eq!(
            send_message_over_ws(&server, "2001:db8::1", raw).await,
            "250 2.0.0 OK: queued\r\n"
        );
        assert_eq!(
            send_message_over_ws(&server, "2001:db8::2", raw).await,
            "250 2.0.0 OK: queued\r\n"
        );
        let limited = send_message_over_ws(&server, "2001:db8::3", raw).await;
        assert!(limited.starts_with("451 4.7.1 Too many messages sent recently."));

        let sent = std::mem::take(&mut *backend.sent.lock().unwrap());
        assert_eq!(sent.len(), 2);
        let msg = &sent[0];
        let from = Mailboxes::from(msg.headers().get::<header::From>().unwrap())
            .into_single()
            .unwrap();
        assert_eq!(from.name.as_deref(), Some("Website Contact"));
        assert_eq!(from.email, default_from_address());
        let reply_to = Mailboxes::from(msg.headers().get::<header::ReplyTo>().unwrap())
            .into_single()
            .unwrap();
        assert_eq!(reply_to.name.as_deref(), Some("Jane"));
        assert_eq!(reply_to.email.to_string(), "jane@google.com");
        let to = Mailboxes::from(msg.headers().get::<header::To>().unwrap())
            .into_single()
            .unwrap();
        assert_eq!(to, default_to_mailbox());
        assert_eq!(
            msg.headers().get_raw("Subject").unwrap(),
            "Website Message: Hi"
        );
        assert!(
            String::from_utf8(msg.formatted())
                .unwrap()
                .contains("Hello there!")
        );
    }

    #[tokio::test]
    async fn maps_dns_and_smtp_backend_errors() {
        let raw = b"From: Jane <jane@google.com>\r\n\r\nHello!\r\n.\r\n";
        for (backend, expected_prefix) in [
            (
                FakeBackend {
                    dns_mode: DnsMode::NoMx,
                    ..FakeBackend::default()
                },
                "554 5.7.1 Invalid sender email address.\r\n",
            ),
            (
                FakeBackend {
                    dns_mode: DnsMode::Error,
                    ..FakeBackend::default()
                },
                "451 4.4.3 Unable to verify sender email domain via DNS.",
            ),
            (
                FakeBackend {
                    fail_send: true,
                    ..FakeBackend::default()
                },
                "451 4.3.0 The server was unable to complete your request.",
            ),
        ] {
            let router = app_with_backend(
                default_from_address(),
                default_to_mailbox(),
                default_allowed_origins(),
                backend,
                MAX_CONCURRENT_WS,
                MAX_CONCURRENT_WS_PER_IP,
            );
            let server =
                TestServer::new(router.into_make_service_with_connect_info::<SocketAddr>());
            let reply = send_message_over_ws(&server, "203.0.113.10", raw).await;
            assert!(
                reply.starts_with(expected_prefix),
                "unexpected reply: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn enforces_concurrent_websocket_limit() {
        let router = app_with_backend(
            default_from_address(),
            default_to_mailbox(),
            default_allowed_origins(),
            FakeBackend::default(),
            1,
            MAX_CONCURRENT_WS_PER_IP,
        );
        let server = TestServer::new(router.into_make_service_with_connect_info::<SocketAddr>());

        let mut ws1 = server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.1")
            .await
            .into_websocket()
            .await;
        let _ = ws1.receive_bytes().await;

        server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.2")
            .await
            .assert_status(StatusCode::SERVICE_UNAVAILABLE);

        ws1.send_message(TestWsMessage::Binary(Bytes::from_static(b"QUIT\r\n")))
            .await;
        let _ = ws1.receive_bytes().await;
        ws1.close().await;

        // Wait briefly for the upgraded task to drop its semaphore permit.
        let mut acquired = false;
        for _ in 0..20 {
            let resp = server
                .get_websocket("/contact")
                .add_header("x-real-ip", "203.0.113.3")
                .await;
            if resp.status_code() == StatusCode::SWITCHING_PROTOCOLS {
                acquired = true;
                resp.into_websocket().await.close().await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(acquired, "semaphore permit was not released after close");
    }

    #[tokio::test]
    async fn enforces_per_ip_concurrent_websocket_limit() {
        let router = app_with_backend(
            default_from_address(),
            default_to_mailbox(),
            default_allowed_origins(),
            FakeBackend::default(),
            MAX_CONCURRENT_WS,
            1,
        );
        let server = TestServer::new(router.into_make_service_with_connect_info::<SocketAddr>());

        let mut ws1 = server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.1")
            .await
            .into_websocket()
            .await;
        let _ = ws1.receive_bytes().await;

        // Same IP exceeds per-IP limit while another IP can still connect.
        server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.1")
            .await
            .assert_status(StatusCode::TOO_MANY_REQUESTS);

        let mut ws_other = server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.2")
            .await
            .into_websocket()
            .await;
        let _ = ws_other.receive_bytes().await;
        ws_other.close().await;

        ws1.send_message(TestWsMessage::Binary(Bytes::from_static(b"QUIT\r\n")))
            .await;
        let _ = ws1.receive_bytes().await;
        ws1.close().await;

        let mut acquired = false;
        for _ in 0..20 {
            let resp = server
                .get_websocket("/contact")
                .add_header("x-real-ip", "203.0.113.1")
                .await;
            if resp.status_code() == StatusCode::SWITCHING_PROTOCOLS {
                acquired = true;
                resp.into_websocket().await.close().await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(acquired, "per-IP permit was not released after close");
    }

    #[tokio::test]
    async fn validates_websocket_origin_header() {
        let router = app_with_backend(
            default_from_address(),
            default_to_mailbox(),
            "https://www.sebastianrasor.com".parse().unwrap(),
            FakeBackend::default(),
            MAX_CONCURRENT_WS,
            MAX_CONCURRENT_WS_PER_IP,
        );
        let server = TestServer::new(router.into_make_service_with_connect_info::<SocketAddr>());

        let allowed = server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.20")
            .add_header("origin", "https://www.sebastianrasor.com")
            .await;
        assert_eq!(allowed.status_code(), StatusCode::SWITCHING_PROTOCOLS);
        allowed.into_websocket().await.close().await;

        for bad_origin in [
            "https://evil.example",
            "null",
            "https://www.sebastianrasor.com.evil.example",
        ] {
            server
                .get_websocket("/contact")
                .add_header("x-real-ip", "203.0.113.21")
                .add_header("origin", bad_origin)
                .await
                .assert_status(StatusCode::FORBIDDEN);
        }

        server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.22")
            .add_header("origin", "https://www.sebastianrasor.com")
            .add_header("origin", "https://evil.example")
            .await
            .assert_status(StatusCode::FORBIDDEN);
    }

    #[test]
    fn gc_runs_within_first_minute_and_throttles_repeat_runs() {
        let quota = Quota::per_hour(const { NonZeroU32::new(12).unwrap() });
        let state = ContactStateInner {
            from_address: default_from_address(),
            to_mailbox: default_to_mailbox(),
            allowed_origins: default_allowed_origins(),
            backend: FakeBackend::default(),
            limiter: RateLimiter::keyed(quota),
            started_at: Instant::now(),
            last_gc_secs: AtomicU64::new(GC_NEVER_RAN),
            ws_slots: Arc::new(Semaphore::new(4)),
            active_ws_per_ip: Arc::new(Mutex::new(HashMap::new())),
            max_ws_per_ip: 4,
        };
        for idx in 0..=RATE_LIMIT_GC_THRESHOLD {
            let ip = IpAddr::from([
                10,
                0,
                u8::try_from(idx / 256).unwrap(),
                u8::try_from(idx % 256).unwrap(),
            ]);
            let _ = state.limiter.check_key(&ClientIp(ip));
        }
        assert!(state.limiter.len() > RATE_LIMIT_GC_THRESHOLD);

        maybe_gc_limiter(&state);
        assert_ne!(state.last_gc_secs.load(Ordering::Relaxed), GC_NEVER_RAN);

        // Storing a recent timestamp confirms throttling blocks back-to-back runs.
        let recent = state.started_at.elapsed().as_secs().saturating_add(10);
        state.last_gc_secs.store(recent, Ordering::Relaxed);
        maybe_gc_limiter(&state);
        assert_eq!(state.last_gc_secs.load(Ordering::Relaxed), recent);
    }

    #[test]
    fn format_error_chain_includes_nested_sources() {
        #[derive(Debug, thiserror::Error)]
        #[error("outer failure")]
        struct Outer(#[source] Inner);

        #[derive(Debug, thiserror::Error)]
        #[error("inner failure")]
        struct Inner;

        let err = Outer(Inner);
        assert_eq!(format_error_chain(&err), "outer failure: inner failure");
    }
}
