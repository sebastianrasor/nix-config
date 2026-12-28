use std::time::Duration;

use axum::extract::ws::{Message as WsMessage, WebSocket};
use bytes::{Bytes, BytesMut};
use mailrs_smtp_proto::{
    Command, EnhancedCode, Event, Response, Session, SessionConfig, format_ehlo_response,
    parse_command, unstuff_data,
};
use tokio::time::{Instant, timeout, timeout_at};

use super::{ClientIp, ContactState, Error, MailBackend, deliver, message::ParseError};

const MAX_COMMAND_BYTES: usize = 1024;
const MAX_BODY_LIMIT_BYTES: usize = 64 * 1024;
const MAX_DATA_FRAME_BYTES: usize = MAX_BODY_LIMIT_BYTES + 5;
pub(super) const MAX_WS_FRAME_BYTES: usize = MAX_BODY_LIMIT_BYTES * 2;
const SMTP_HOSTNAME: &str = "www.sebastianrasor.com";
const TIMEOUT_REPLY: &[u8] = b"421 4.4.2 Timeout waiting for client input.\r\n";
// Matches nginx proxy_read_timeout / proxy_send_timeout (30s) for idle WebSockets.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
// Hard cap on total SMTP WebSocket lifetime so trickled bytes or pings cannot pin permits.
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);
// Bounded best-effort flush for 421 timeout and WebSocket close frames.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

impl From<Error> for Response {
    fn from(err: Error) -> Self {
        let message = err.to_string();
        let (code, class, subject, detail) = match err {
            Error::Invalid(ParseError::BodyTooLong | ParseError::HeaderTooLong) => (552, 5, 3, 4),
            Error::Invalid(
                ParseError::MissingFrom | ParseError::MissingBody | ParseError::InvalidHeader,
            ) => (554, 5, 6, 0),
            Error::Invalid(ParseError::InvalidEmail) => (554, 5, 7, 1),
            Error::RateLimited(_) => (451, 4, 7, 1),
            Error::Dns(_) => (451, 4, 4, 3),
            Error::Smtp(_) => (451, 4, 3, 0),
        };
        Self::new(
            code,
            Some(EnhancedCode {
                class,
                subject,
                detail,
            }),
            message,
        )
    }
}

enum Mode {
    Command,
    Data,
}

struct TooLarge;

fn find_delimiter(buf: &[u8], delim: &[u8], scanned: &mut usize) -> Option<usize> {
    let start = scanned.saturating_sub(delim.len() - 1);
    if let Some(pos) = buf[start..].windows(delim.len()).position(|w| w == delim) {
        *scanned = 0;
        Some(start + pos + delim.len())
    } else {
        *scanned = buf.len();
        None
    }
}

fn take_frame(
    rx: &mut BytesMut,
    end: Option<usize>,
    max: usize,
) -> Option<Result<BytesMut, TooLarge>> {
    match end {
        Some(end) if end <= max => Some(Ok(rx.split_to(end))),
        Some(_) => Some(Err(TooLarge)),
        None => (rx.len() > max).then_some(Err(TooLarge)),
    }
}

pub(super) async fn serve<B: MailBackend>(
    socket: WebSocket,
    state: ContactState<B>,
    client_ip: ClientIp,
) {
    serve_with_timeouts(socket, state, client_ip, IDLE_TIMEOUT, SESSION_TIMEOUT).await;
}

async fn serve_with_timeouts<B: MailBackend>(
    mut socket: WebSocket,
    state: ContactState<B>,
    client_ip: ClientIp,
    idle_timeout: Duration,
    session_timeout: Duration,
) {
    let session_deadline = Instant::now() + session_timeout;
    if timeout_at(
        session_deadline,
        run_session(
            &mut socket,
            &state,
            client_ip,
            idle_timeout,
            session_deadline,
        ),
    )
    .await
    .is_err()
    {
        let _ = timeout(
            CLOSE_TIMEOUT,
            socket.send(WsMessage::Binary(Bytes::from_static(TIMEOUT_REPLY))),
        )
        .await;
    }
    let _ = timeout(CLOSE_TIMEOUT, socket.send(WsMessage::Close(None))).await;
}

async fn flush(socket: &mut WebSocket, out: &mut String) -> Result<(), axum::Error> {
    if !out.is_empty() {
        socket
            .send(WsMessage::Binary(Bytes::from(std::mem::take(out))))
            .await?;
    }
    Ok(())
}

enum CommandOutcome {
    Continue,
    EnterData,
    Shutdown,
}

fn handle_command(session: &mut Session, raw: &[u8], out: &mut String) -> CommandOutcome {
    let Some(cmd) = raw
        .strip_suffix(b"\r\n")
        .and_then(|s| str::from_utf8(s).ok())
        .and_then(|s| parse_command(s).ok())
    else {
        out.push_str(&Response::syntax_error().format());
        return CommandOutcome::Continue;
    };
    match session.handle_command(&cmd) {
        Event::Reply(_) if matches!(cmd, Command::Ehlo(_)) => out.push_str(&format_ehlo_response(
            &session.hostname,
            &session.capabilities(),
        )),
        Event::Reply(resp) => out.push_str(&resp.format()),
        Event::NeedData { .. } => {
            out.push_str(&Response::data_start().format());
            return CommandOutcome::EnterData;
        }
        Event::Shutdown(resp) => {
            out.push_str(&resp.format());
            return CommandOutcome::Shutdown;
        }
        Event::StartTls(_) | Event::NeedAuth { .. } | Event::AuthChallenge { .. } => {
            out.push_str(&Response::bad_sequence().format());
        }
    }
    CommandOutcome::Continue
}

async fn run_session<B: MailBackend>(
    socket: &mut WebSocket,
    state: &ContactState<B>,
    client_ip: ClientIp,
    idle_timeout: Duration,
    session_deadline: Instant,
) -> Result<(), axum::Error> {
    let mut session = Session::new(
        SMTP_HOSTNAME,
        SessionConfig {
            max_size: MAX_BODY_LIMIT_BYTES as u64,
            ..SessionConfig::default()
        },
    );
    let mut mode = Mode::Command;
    let mut rx = BytesMut::new();
    let mut scanned = 0usize;
    let mut out = String::new();
    let mut idle_deadline = Instant::now() + idle_timeout;

    let greeting = Response::new(220, None, format!("{SMTP_HOSTNAME} ESMTP")).format();
    socket
        .send(WsMessage::Binary(Bytes::from(greeting)))
        .await?;

    loop {
        let msg = match timeout_at(idle_deadline.min(session_deadline), socket.recv()).await {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => return Err(err),
            Ok(None) => return Ok(()),
            Err(_) => {
                let _ = timeout(
                    CLOSE_TIMEOUT,
                    socket.send(WsMessage::Binary(Bytes::from_static(TIMEOUT_REPLY))),
                )
                .await;
                return Ok(());
            }
        };

        match msg {
            WsMessage::Binary(b) => {
                idle_deadline = Instant::now() + idle_timeout;
                rx.extend_from_slice(&b);
            }
            WsMessage::Text(t) => {
                idle_deadline = Instant::now() + idle_timeout;
                rx.extend_from_slice(t.as_bytes());
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            WsMessage::Close(_) => return Ok(()),
        }

        loop {
            match mode {
                Mode::Command => {
                    let end = find_delimiter(&rx, b"\r\n", &mut scanned);
                    let Some(frame) = take_frame(&mut rx, end, MAX_COMMAND_BYTES) else {
                        break;
                    };
                    let Ok(raw) = frame else {
                        out.push_str(&Response::syntax_error().format());
                        return flush(socket, &mut out).await;
                    };
                    match handle_command(&mut session, &raw, &mut out) {
                        CommandOutcome::Continue => {}
                        CommandOutcome::EnterData => {
                            mode = Mode::Data;
                            scanned = 0;
                        }
                        CommandOutcome::Shutdown => return flush(socket, &mut out).await,
                    }
                }
                Mode::Data => {
                    let end = if rx.starts_with(b".\r\n") {
                        scanned = 0;
                        Some(3)
                    } else {
                        find_delimiter(&rx, b"\r\n.\r\n", &mut scanned)
                    };
                    let Some(frame) = take_frame(&mut rx, end, MAX_DATA_FRAME_BYTES) else {
                        break;
                    };
                    let Ok(raw) = frame else {
                        out.push_str(&Response::too_large().format());
                        return flush(socket, &mut out).await;
                    };
                    mode = Mode::Command;
                    scanned = 0;
                    flush(socket, &mut out).await?;
                    let reply = deliver(state, client_ip, &unstuff_data(&raw))
                        .await
                        .map_or_else(Response::from, |()| Response::data_ok());
                    out.push_str(&reply.format());
                }
            }
        }

        flush(socket, &mut out).await?;
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum_test::{TestServer, WsMessage as TestWsMessage};
    use bytes::Bytes;

    use super::{MAX_COMMAND_BYTES, MAX_DATA_FRAME_BYTES};
    use crate::contact::{Config, app};

    #[tokio::test]
    async fn speaks_esmtp_and_rejects_invalid_submissions_over_websocket() {
        let server = TestServer::new(
            app(Config::default())
                .unwrap()
                .into_make_service_with_connect_info::<SocketAddr>(),
        );

        server
            .get_websocket("/contact")
            .add_header("x-real-ip", "not-an-ip")
            .await
            .assert_status_bad_request();

        server
            .get_websocket("/contact")
            .add_header("x-real-ip", "127.0.0.1")
            .add_header("x-real-ip", "127.0.0.2")
            .await
            .assert_status_bad_request();

        let connect = async || {
            server
                .get_websocket("/contact")
                .add_header("x-real-ip", "127.0.0.1")
                .await
                .into_websocket()
                .await
        };

        let mut ws = connect().await;
        assert_eq!(
            String::from_utf8(ws.receive_bytes().await.into()).unwrap(),
            "220 www.sebastianrasor.com ESMTP\r\n"
        );

        let mut send = async |bytes: &'static [u8]| {
            ws.send_message(TestWsMessage::Binary(Bytes::from_static(bytes)))
                .await;
            String::from_utf8(ws.receive_bytes().await.into()).unwrap()
        };

        let ehlo = send(b"EHLO localhost\r\n").await;
        assert!(ehlo.contains("250-PIPELINING\r\n") && ehlo.contains("250 SIZE 65536\r\n"));
        assert!(
            send(b"MAIL FROM:<root@www> SIZE=999999\r\n")
                .await
                .starts_with("552 5.3.4 ")
        );
        assert_eq!(
            send(b"MAIL FROM:<root@www> SIZE=64\r\nRCPT TO:<sebastian@www.sebastianrasor.com>\r\nDATA\r\n").await,
            "250 2.1.0 OK\r\n250 2.1.5 OK\r\n354 Start mail input; end with <CRLF>.<CRLF>\r\n"
        );
        assert_eq!(
            send(b"From: Bot <bot@10minutemail.com>\r\n\r\nHello!\r\n.\r\n").await,
            "554 5.7.1 Invalid sender email address.\r\n"
        );
        let _ =
            send(b"MAIL FROM:<root@www>\r\nRCPT TO:<sebastian@www.sebastianrasor.com>\r\nDATA\r\n")
                .await;
        assert_eq!(
            send(b"Date: Sun, 22 Nov 2026 12:00:00 +0000\r\n\r\n..Dot-stuffed line\r\n.\r\n").await,
            "554 5.6.0 The From header is required.\r\n"
        );
        let _ =
            send(b"MAIL FROM:<root@www>\r\nRCPT TO:<sebastian@www.sebastianrasor.com>\r\nDATA\r\n")
                .await;
        assert_eq!(
            send(b".\r\n").await,
            "554 5.6.0 The message body is required.\r\n"
        );
        assert_eq!(send(b"QUIT\r\n").await, "221 2.0.0 Bye\r\n");
        ws.close().await;

        let half = MAX_DATA_FRAME_BYTES / 2 + 1;
        for (setup, chunks, code) in [
            (None, vec![vec![b'A'; MAX_COMMAND_BYTES + 1]], "500 "),
            (
                Some(b"EHLO localhost\r\nMAIL FROM:<root@www>\r\nRCPT TO:<sebastian@www.sebastianrasor.com>\r\nDATA\r\n".as_slice()),
                vec![vec![b'x'; half], vec![b'x'; half]],
                "552 ",
            ),
        ] {
            let mut ws = connect().await;
            let _ = ws.receive_bytes().await;
            if let Some(cmd) = setup {
                ws.send_message(TestWsMessage::Binary(Bytes::from_static(cmd)))
                    .await;
                let _ = ws.receive_bytes().await;
            }
            for chunk in chunks {
                ws.send_message(TestWsMessage::Binary(Bytes::from(chunk)))
                    .await;
            }
            assert!(
                String::from_utf8(ws.receive_bytes().await.into())
                    .unwrap()
                    .starts_with(code)
            );
            assert!(matches!(
                ws.receive_message().await,
                TestWsMessage::Close(_)
            ));
        }
    }

    #[tokio::test]
    async fn pings_do_not_extend_idle_or_session_timeout() {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex, atomic::AtomicU64};
        use std::time::{Duration, Instant as StdInstant};

        use axum::{
            Router,
            extract::{State, WebSocketUpgrade},
            response::IntoResponse as _,
            routing::any,
        };
        use governor::{Quota, RateLimiter};
        use hickory_resolver::proto::rr::Name;
        use lettre::Message;
        use tokio::sync::Semaphore;

        use super::serve_with_timeouts;
        use crate::contact::{
            ClientIp, ContactState, ContactStateInner, Error, GC_NEVER_RAN, MailBackend,
            default_allowed_origins, default_from_address, default_to_mailbox,
        };

        #[derive(Clone)]
        struct NoopBackend;
        impl MailBackend for NoopBackend {
            fn verify_mx(
                &self,
                _fqdn: Name,
            ) -> impl std::future::Future<Output = Result<(), Error>> + Send {
                std::future::ready(Ok(()))
            }
            fn send(
                &self,
                _message: Message,
            ) -> impl std::future::Future<Output = Result<(), Error>> + Send {
                std::future::ready(Ok(()))
            }
        }

        let quota = Quota::per_hour(const { std::num::NonZeroU32::new(12).unwrap() });
        let state = ContactState(Arc::new(ContactStateInner {
            from_address: default_from_address(),
            to_mailbox: default_to_mailbox(),
            allowed_origins: default_allowed_origins(),
            backend: NoopBackend,
            limiter: RateLimiter::keyed(quota),
            started_at: StdInstant::now(),
            last_gc_secs: AtomicU64::new(GC_NEVER_RAN),
            ws_slots: Arc::new(Semaphore::new(4)),
            active_ws_per_ip: Arc::new(Mutex::new(HashMap::new())),
            max_ws_per_ip: 4,
        }));
        let router = Router::new()
            .route(
                "/contact",
                any(
                    |State(st): State<ContactState<NoopBackend>>,
                     ws: WebSocketUpgrade,
                     ip: ClientIp| async move {
                        ws.on_upgrade(move |socket| {
                            serve_with_timeouts(
                                socket,
                                st,
                                ip,
                                Duration::from_millis(120),
                                Duration::from_millis(300),
                            )
                        })
                        .into_response()
                    },
                ),
            )
            .with_state(state);

        let server = TestServer::new(router.into_make_service_with_connect_info::<SocketAddr>());
        let mut ws = server
            .get_websocket("/contact")
            .add_header("x-real-ip", "203.0.113.9")
            .await
            .into_websocket()
            .await;
        assert_eq!(
            String::from_utf8(ws.receive_bytes().await.into()).unwrap(),
            "220 www.sebastianrasor.com ESMTP\r\n"
        );

        let ping_task = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                ws.send_message(TestWsMessage::Ping(Bytes::from_static(b"hi")))
                    .await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                if let Ok(msg) =
                    tokio::time::timeout(Duration::from_millis(10), ws.receive_message()).await
                    && matches!(msg, TestWsMessage::Binary(_))
                {
                    break msg;
                }
            }
        })
        .await
        .expect("session should time out despite pings");
        let TestWsMessage::Binary(reply) = ping_task else {
            panic!("expected 421 binary reply, got {ping_task:?}");
        };
        assert_eq!(reply.as_ref(), super::TIMEOUT_REPLY);
    }

    #[test]
    fn maps_parse_errors_to_specific_rfc3463_codes() {
        use super::{ParseError, Response};
        use crate::contact::Error;

        for (parse_err, expected_prefix) in [
            (ParseError::BodyTooLong, "552 5.3.4 "),
            (ParseError::HeaderTooLong, "552 5.3.4 "),
            (ParseError::MissingFrom, "554 5.6.0 "),
            (ParseError::MissingBody, "554 5.6.0 "),
            (ParseError::InvalidHeader, "554 5.6.0 "),
            (ParseError::InvalidEmail, "554 5.7.1 "),
        ] {
            let formatted = Response::from(Error::from(parse_err)).format();
            assert!(
                formatted.starts_with(expected_prefix),
                "expected {expected_prefix}, got {formatted}"
            );
        }
    }
}
