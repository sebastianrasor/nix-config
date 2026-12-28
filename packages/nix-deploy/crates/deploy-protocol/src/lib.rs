//! Shared wire protocol, framing, validation, and key utilities for `nix-deploy`.

pub mod frames;
pub mod keys;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// ALPN protocol identifier negotiated over Iroh QUIC connections.
pub const DEPLOY_ALPN: &[u8] = b"rasor-deploy/1";

/// Maximum size in bytes of any length-prefixed JSON control frame.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Errors returned by protocol framing, validation, and key utilities.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame size {len} exceeds limit {max} (or is empty)")]
    FrameTooLarge { len: usize, max: usize },
    #[error("invalid cache path {0:?}")]
    InvalidCachePath(String),
    #[error("{0}")]
    InvalidKey(String),
    #[error("unknown deploy phase {0:?}")]
    UnknownPhase(String),
    #[error("unknown path kind {0:?}")]
    UnknownPathKind(String),
}

/// Lifecycle phase of a NixOS host deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeployPhase {
    Queued,
    WaitingForPeers,
    Realising,
    Switching,
    Verifying,
    Committing,
    Succeeded,
    RollingBack,
    RolledBack,
    FailedRealise,
    FailedSwitch,
    FailedRollback,
}

impl DeployPhase {
    /// Canonical `snake_case` string used in SQLite, UI, and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::WaitingForPeers => "waiting_for_peers",
            Self::Realising => "realising",
            Self::Switching => "switching",
            Self::Verifying => "verifying",
            Self::Committing => "committing",
            Self::Succeeded => "succeeded",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::FailedRealise => "failed_realise",
            Self::FailedSwitch => "failed_switch",
            Self::FailedRollback => "failed_rollback",
        }
    }

    /// Return whether this phase is terminal (no further transitions expected).
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded
                | Self::RolledBack
                | Self::FailedRealise
                | Self::FailedSwitch
                | Self::FailedRollback
        )
    }

    /// Return whether work is actively running on the target host.
    #[must_use]
    pub const fn is_in_progress(self) -> bool {
        matches!(
            self,
            Self::WaitingForPeers
                | Self::Realising
                | Self::Switching
                | Self::Verifying
                | Self::Committing
                | Self::RollingBack
        )
    }

    /// Return the corresponding GitHub Deployment status state string.
    #[must_use]
    pub const fn github_state(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::WaitingForPeers
            | Self::Realising
            | Self::Switching
            | Self::Verifying
            | Self::Committing
            | Self::RollingBack => "in_progress",
            Self::Succeeded => "success",
            Self::RolledBack | Self::FailedRealise | Self::FailedSwitch | Self::FailedRollback => {
                "failure"
            }
        }
    }
}

impl std::fmt::Display for DeployPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for DeployPhase {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "waiting_for_peers" => Ok(Self::WaitingForPeers),
            "realising" => Ok(Self::Realising),
            "switching" => Ok(Self::Switching),
            "verifying" => Ok(Self::Verifying),
            "committing" => Ok(Self::Committing),
            "succeeded" => Ok(Self::Succeeded),
            "rolling_back" => Ok(Self::RollingBack),
            "rolled_back" => Ok(Self::RolledBack),
            "failed_realise" => Ok(Self::FailedRealise),
            "failed_switch" => Ok(Self::FailedSwitch),
            "failed_rollback" => Ok(Self::FailedRollback),
            _ => Err(ProtocolError::UnknownPhase(s.to_owned())),
        }
    }
}

/// Multiplexed stream discriminator written as the first frame of every Iroh bi-stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamKind {
    Control,
    CacheProxy(CacheRequest),
}

/// HTTP method forwarded through the authenticated Harmonia cache proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CacheMethod {
    Get,
    Head,
}

/// Binary cache request sent from `deploy-agent` to `deploy-server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheRequest {
    pub method: CacheMethod,
    pub path: String,
}

/// Binary cache response header returned before raw NAR/narinfo bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheResponseHead {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
}

/// Whether `path` uses only Nix base32 characters (`0-9`, `a-d`, `f-n`, `p-s`, `v-z`).
fn is_nix_base32(text: &str) -> bool {
    text.len() == 32
        && text.bytes().all(
            |b| matches!(b, b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b's' | b'v'..=b'z'),
        )
}

fn is_safe_nar_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate a Harmonia binary-cache request path against a strict allowlist.
///
/// Permits only `/nix-cache-info`, `/<32-nixbase32>.narinfo`, and
/// `/nar/<safe-name>` (optionally with `?hash=<32-nixbase32>`).
///
/// # Errors
/// Returns [`ProtocolError::InvalidCachePath`] for any path outside the allowlist.
pub fn validate_cache_path(path: &str) -> Result<(), ProtocolError> {
    if path == "/nix-cache-info" {
        return Ok(());
    }
    if let Some(hash) = path
        .strip_prefix('/')
        .and_then(|s| s.strip_suffix(".narinfo"))
        && is_nix_base32(hash)
    {
        return Ok(());
    }
    if let Some(rest) = path.strip_prefix("/nar/") {
        let (name, query) = match rest.split_once('?') {
            Some((name, query)) => (name, Some(query)),
            None => (rest, None),
        };
        let query_valid = query.is_none_or(|q| q.strip_prefix("hash=").is_some_and(is_nix_base32));
        if is_safe_nar_name(name) && query_valid {
            return Ok(());
        }
    }
    Err(ProtocolError::InvalidCachePath(path.to_owned()))
}

/// Network path quality reported for an active Iroh connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    Direct,
    Relayed,
    Unknown,
}

impl PathKind {
    /// Recommended Nix substituter priority (lower is preferred over `cache.nixos.org` at 40).
    #[must_use]
    pub const fn cache_priority(self) -> u16 {
        match self {
            Self::Direct => 30,
            Self::Relayed | Self::Unknown => 50,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relayed => "relayed",
            Self::Unknown => "unknown",
        }
    }
}

impl std::str::FromStr for PathKind {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "direct" => Ok(Self::Direct),
            "relayed" => Ok(Self::Relayed),
            "unknown" => Ok(Self::Unknown),
            _ => Err(ProtocolError::UnknownPathKind(s.to_owned())),
        }
    }
}

/// Command sent from `deploy-server` to `deploy-agent` to activate a store path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployCommand {
    pub deployment_id: u64,
    pub store_path: String,
    pub build_id: Option<u64>,
    pub force: bool,
}

/// Structured deployment phase update or durable completion report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseReport {
    pub deployment_id: u64,
    pub store_path: String,
    pub previous_path: Option<String>,
    pub phase: DeployPhase,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub diff: Option<String>,
}

/// Sequenced switch log chunk emitted by `deploy-agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogChunk {
    pub deployment_id: u64,
    pub seq: u64,
    pub text: String,
}

/// Messages sent from `deploy-agent` to `deploy-server` on the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentMessage {
    Hello {
        host: String,
        current_system: Option<String>,
        booted_system: Option<String>,
        active_deployment_id: Option<u64>,
        path_kind: PathKind,
    },
    HeartbeatAck {
        nonce: u64,
        path_kind: PathKind,
    },
    VerifyRequest {
        nonce: u64,
    },
    PhaseUpdate(PhaseReport),
    LogChunk(LogChunk),
    PendingReport(PhaseReport),
}

/// Messages sent from `deploy-server` to `deploy-agent` on the control stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Deploy(DeployCommand),
    Rollback { deployment_id: u64 },
    Heartbeat { nonce: u64 },
    VerifyAck { nonce: u64 },
    AckReport { deployment_id: u64 },
}

/// Messages sent from transient `deploy-agent switch` worker to daemon over `worker.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerMessage {
    PhaseUpdate(PhaseReport),
    LogChunk(LogChunk),
    VerifyConnectivity { timeout_secs: u64 },
    FinalReport(PhaseReport),
}

/// Reply returned by `deploy-agent` daemon over `worker.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerReply {
    Ok,
    Verified { reachable: bool },
    Acked,
}

/// Request sent by `deploy` CLI to `deploy-server` over the control Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlRequest {
    Notify {
        hydra_json: String,
        runlog_uuid: Option<String>,
    },
    Status,
    Retry {
        host: String,
    },
    Rollback {
        host: String,
    },
    Logs {
        host: String,
        deployment_id: Option<u64>,
        follow: bool,
    },
}

/// Host summary returned by `ControlRequest::Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatusRow {
    pub host: String,
    pub online: bool,
    pub path_kind: PathKind,
    pub current_system: Option<String>,
    pub desired_store_path: Option<String>,
    pub latest_deployment_id: Option<u64>,
    pub phase: Option<DeployPhase>,
    pub updated_at: Option<i64>,
}

/// Event streamed back from `deploy-server` to `deploy` CLI over the control Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ControlEvent {
    LogLine { stderr: bool, line: String },
    StatusSnapshot { hosts: Vec<HostStatusRow> },
    LogChunk { text: String },
    Done { exit_code: i32 },
    Error { message: String },
}

/// Validate a hostname for safe use in URLs, filenames, and CLI arguments.
#[must_use]
pub fn is_safe_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && !host.ends_with('.')
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{read_frame, write_frame};
    use crate::keys::{encode_secret_key, generate_keypair, parse_secret_key};

    #[test]
    fn cache_path_allowlist() {
        assert!(validate_cache_path("/nix-cache-info").is_ok());
        assert!(validate_cache_path("/0123456789abcdfghijklmnpqrsvwxyz.narinfo").is_ok());
        assert!(validate_cache_path("/nar/0123abc-pkg.nar.xz").is_ok());
        assert!(validate_cache_path("/nar/0123abc.nar.zst").is_ok());
        assert!(
            validate_cache_path(
                "/nar/04fni1dnlb4bzqg6sdxcsys9r321yg7k2mjg1ni46qnncalgrfdv.nar?hash=1h187avfwnrs2cgs8m3ymn5m8k9scpl7"
            )
            .is_ok()
        );

        for bad in [
            "/",
            "/../etc/passwd",
            "/nix-cache-info?foo=1",
            "/nar/../secret",
            "/nar/.hidden",
            "/nar/sub/file.nar",
            "/nar/sample.nar?",
            "/nar/sample.nar?evil=1",
            "/nar/sample.nar?hash=short",
            "/nar/sample.nar?hash=0123456789abcdeo0123456789abcde",
            "/nar/sample.nar?hash=1h187avfwnrs2cgs8m3ymn5m8k9scpl7&extra=1",
            "//nix-cache-info",
            "/short.narinfo",
            "/0123456789abcdeo0123456789abcde.narinfo", // 'e' and 'o' invalid in nix base32
            "/0123456789abcdfghijklmnpqrsvwxyz.narinfo?hash=1h187avfwnrs2cgs8m3ymn5m8k9scpl7",
            "/0123456789abcdfghijklmnpqrsvwxyz.narinfo#frag",
            "/metrics",
            "/secret",
        ] {
            assert!(
                validate_cache_path(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn key_round_trip() {
        let (secret, id) = generate_keypair();
        let encoded = encode_secret_key(&secret);
        assert_eq!(encoded.len(), 64);
        let decoded = parse_secret_key(&format!("{encoded}\n")).expect("parse secret");
        assert_eq!(decoded.public(), id);
        assert!(parse_secret_key("not-hex").is_err());
        assert!(parse_secret_key("abcd").is_err());
    }

    #[test]
    fn phase_properties() {
        assert!(DeployPhase::Succeeded.is_terminal());
        assert!(DeployPhase::RolledBack.is_terminal());
        assert!(!DeployPhase::Verifying.is_terminal());
        assert!(DeployPhase::Verifying.is_in_progress());
        assert!(DeployPhase::RollingBack.is_in_progress());
        assert!(!DeployPhase::Queued.is_in_progress());
        assert_eq!(DeployPhase::RolledBack.github_state(), "failure");
        assert_eq!(DeployPhase::Committing.github_state(), "in_progress");
    }

    #[test]
    fn phase_and_path_kind_from_str_round_trip() {
        for phase in [
            DeployPhase::Queued,
            DeployPhase::WaitingForPeers,
            DeployPhase::Realising,
            DeployPhase::Switching,
            DeployPhase::Verifying,
            DeployPhase::Committing,
            DeployPhase::Succeeded,
            DeployPhase::RollingBack,
            DeployPhase::RolledBack,
            DeployPhase::FailedRealise,
            DeployPhase::FailedSwitch,
            DeployPhase::FailedRollback,
        ] {
            assert_eq!(phase.as_str().parse::<DeployPhase>().ok(), Some(phase));
        }
        assert!(matches!(
            "bogus".parse::<DeployPhase>(),
            Err(ProtocolError::UnknownPhase(_))
        ));

        for kind in [PathKind::Direct, PathKind::Relayed, PathKind::Unknown] {
            assert_eq!(kind.as_str().parse::<PathKind>().ok(), Some(kind));
        }
        assert!(matches!(
            "bogus".parse::<PathKind>(),
            Err(ProtocolError::UnknownPathKind(_))
        ));
    }

    #[test]
    fn tagged_newtype_json_round_trip() {
        let report = PhaseReport {
            deployment_id: 7,
            store_path: "/nix/store/next".to_owned(),
            previous_path: Some("/nix/store/prev".to_owned()),
            phase: DeployPhase::Verifying,
            started_at: 100,
            finished_at: None,
            diff: Some("a -> b".to_owned()),
        };
        let agent_phase = AgentMessage::PhaseUpdate(report.clone());
        let json = serde_json::to_string(&agent_phase).expect("serialize agent phase");
        assert_eq!(
            serde_json::from_str::<AgentMessage>(&json).expect("deserialize agent phase"),
            agent_phase
        );

        let agent_chunk = AgentMessage::LogChunk(LogChunk {
            deployment_id: 7,
            seq: 2,
            text: "ok\n".to_owned(),
        });
        let json = serde_json::to_string(&agent_chunk).expect("serialize log chunk");
        assert_eq!(
            serde_json::from_str::<AgentMessage>(&json).expect("deserialize log chunk"),
            agent_chunk
        );

        let worker_final = WorkerMessage::FinalReport(report);
        let json = serde_json::to_string(&worker_final).expect("serialize worker final");
        assert_eq!(
            serde_json::from_str::<WorkerMessage>(&json).expect("deserialize worker final"),
            worker_final
        );
    }

    #[tokio::test]
    async fn frame_round_trip_and_limits() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let msg = ServerMessage::Heartbeat { nonce: 42 };
        write_frame(&mut client, &msg).await.expect("write");
        let got: ServerMessage = read_frame(&mut server).await.expect("read").expect("some");
        assert_eq!(got, msg);

        drop(client);
        let eof: Option<ServerMessage> = read_frame(&mut server).await.expect("eof");
        assert!(eof.is_none());

        let oversize = u32::try_from(MAX_FRAME_BYTES).expect("fits in u32") + 1;
        let mut oversize_reader = std::io::Cursor::new(oversize.to_be_bytes());
        assert!(matches!(
            read_frame::<_, ServerMessage>(&mut oversize_reader).await,
            Err(ProtocolError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn safe_host_validation() {
        for good in [
            "nephele",
            "web-01.example.com",
            "host_1",
            "a",
            &"a".repeat(253),
        ] {
            assert!(is_safe_host(good), "expected {good:?} to be accepted");
        }
        for bad in [
            "",
            ".",
            "..",
            "-x",
            "--help",
            ".hidden",
            "trailing.",
            "a..b",
            "bad/host",
            "bad host",
            &"a".repeat(254),
        ] {
            assert!(!is_safe_host(bad), "expected {bad:?} to be rejected");
        }
    }
}
