//! Configuration parsing, validation, secret key loading, and routing tables.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use iroh_base::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

const MAX_SECRET_KEY_BYTES: usize = 4096;

const fn default_max_connections() -> usize {
    2048
}

const fn default_max_handshakes() -> usize {
    256
}

const fn default_timeout_ms() -> u64 {
    5000
}

const fn default_idle_timeout_secs() -> u64 {
    900
}

/// Edge listener and origin allowlist configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeConfig {
    pub http_listen: Vec<SocketAddr>,
    pub https_listen: Vec<SocketAddr>,
    pub quic_port: u16,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_max_handshakes")]
    pub max_handshakes: usize,
    #[serde(default = "default_timeout_ms")]
    pub handshake_timeout_ms: u64,
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    pub origins: Vec<OriginPeerConfig>,
}

/// Allowed origin peer and the public TLS/HTTP domains routed to it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginPeerConfig {
    pub name: String,
    pub endpoint_id: EndpointId,
    pub domains: Vec<String>,
}

/// Origin connector configuration pointing at the public edge and local backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginConfig {
    pub edge_endpoint_id: EndpointId,
    pub edge_endpoint: String,
    pub backend_addr: SocketAddr,
    #[serde(default = "default_timeout_ms")]
    pub backend_connect_timeout_ms: u64,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

/// Validated, normalized lookup table built from [`EdgeConfig`].
#[derive(Debug, Clone)]
pub struct RoutingTable {
    domains: HashMap<String, EndpointId>,
    origins: HashMap<EndpointId, String>,
}

impl RoutingTable {
    /// Return whether `domain` (already ASCII-lowercased) is allowed.
    #[must_use]
    pub fn has_domain(&self, domain: &str) -> bool {
        self.domains.contains_key(domain)
    }

    /// Look up the origin [`EndpointId`] owning `domain`.
    #[must_use]
    pub fn origin_for_domain(&self, domain: &str) -> Option<EndpointId> {
        self.domains.get(domain).copied()
    }

    /// Return the configured human-readable name for an allowed origin peer.
    #[must_use]
    pub fn origin_name(&self, endpoint_id: EndpointId) -> Option<&str> {
        self.origins.get(&endpoint_id).map(String::as_str)
    }

    /// Return whether `endpoint_id` is authorized to connect as an origin.
    #[must_use]
    pub fn is_allowed_origin(&self, endpoint_id: EndpointId) -> bool {
        self.origins.contains_key(&endpoint_id)
    }

    /// Return all allowed origin [`EndpointId`]s.
    #[must_use]
    pub fn allowed_origin_ids(&self) -> HashSet<EndpointId> {
        self.origins.keys().copied().collect()
    }
}

impl EdgeConfig {
    /// Load and validate an edge configuration file from JSON.
    ///
    /// # Errors
    /// Returns an error if reading, parsing, or validating the configuration fails.
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read edge config {}", path.display()))?;
        let cfg: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parse edge config {}", path.display()))?;
        let _ = cfg.build_routing_table()?;
        Ok(cfg)
    }

    /// Validate `self` and build a normalized [`RoutingTable`].
    ///
    /// # Errors
    /// Returns an error if limits are zero, origins are empty, or domains/IDs are invalid or duplicated.
    pub fn build_routing_table(&self) -> anyhow::Result<RoutingTable> {
        if self.max_connections == 0 {
            bail!("max_connections must be greater than 0");
        }
        if self.max_handshakes == 0 {
            bail!("max_handshakes must be greater than 0");
        }
        if self.handshake_timeout_ms == 0 {
            bail!("handshake_timeout_ms must be greater than 0");
        }
        if self.idle_timeout_secs == 0 {
            bail!("idle_timeout_secs must be greater than 0");
        }
        if self.origins.is_empty() {
            bail!("edge config must declare at least one origin");
        }

        let mut domains = HashMap::new();
        let mut origins = HashMap::new();

        for origin in &self.origins {
            if origin.name.trim().is_empty() {
                bail!("origin name must not be empty");
            }
            if origins
                .insert(origin.endpoint_id, origin.name.clone())
                .is_some()
            {
                bail!("duplicate origin endpoint_id {}", origin.endpoint_id);
            }
            if origin.domains.is_empty() {
                bail!("origin '{}' must declare at least one domain", origin.name);
            }
            for raw_domain in &origin.domains {
                let domain = normalize_domain(raw_domain)?;
                if let Some(existing) = domains.insert(domain.clone(), origin.endpoint_id) {
                    bail!("duplicate domain '{domain}' (already routed to {existing})");
                }
            }
        }

        Ok(RoutingTable { domains, origins })
    }

    /// Return the configured handshake timeout.
    #[must_use]
    pub const fn handshake_timeout(&self) -> Duration {
        Duration::from_millis(self.handshake_timeout_ms)
    }

    /// Return the configured idle relay timeout.
    #[must_use]
    pub const fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs)
    }
}

impl OriginConfig {
    /// Load and validate an origin configuration file from JSON.
    ///
    /// # Errors
    /// Returns an error if reading, parsing, or validating the configuration fails.
    pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read origin config {}", path.display()))?;
        let cfg: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parse origin config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate origin configuration invariants.
    ///
    /// # Errors
    /// Returns an error if `edge_endpoint` is empty or limits/timeouts are zero.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.edge_endpoint.trim().is_empty() {
            bail!("edge_endpoint must not be empty");
        }
        if !self.edge_endpoint.contains(':') {
            bail!(
                "edge_endpoint '{}' must include a port (host:port)",
                self.edge_endpoint
            );
        }
        if self.backend_connect_timeout_ms == 0 {
            bail!("backend_connect_timeout_ms must be greater than 0");
        }
        if self.max_connections == 0 {
            bail!("max_connections must be greater than 0");
        }
        if self.idle_timeout_secs == 0 {
            bail!("idle_timeout_secs must be greater than 0");
        }
        Ok(())
    }

    /// Return the configured backend connect timeout.
    #[must_use]
    pub const fn backend_connect_timeout(&self) -> Duration {
        Duration::from_millis(self.backend_connect_timeout_ms)
    }

    /// Return the configured idle relay timeout.
    #[must_use]
    pub const fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs)
    }
}

fn normalize_domain(raw: &str) -> anyhow::Result<String> {
    let domain = raw.to_ascii_lowercase();
    if domain.is_empty() {
        bail!("domain must not be empty");
    }
    if domain.starts_with('.') || domain.ends_with('.') {
        bail!("domain '{raw}' must not start or end with '.'");
    }
    if domain
        .bytes()
        .any(|b| b.is_ascii_whitespace() || matches!(b, b':' | b'/' | b'\\' | b'?' | b'#'))
    {
        bail!("domain '{raw}' contains invalid characters");
    }
    Ok(domain)
}

/// Load a hex-encoded 32-byte Ed25519 Iroh secret key from `path`.
///
/// # Errors
/// Returns an error if opening/reading the file fails, the file exceeds 4 KiB,
/// or its trimmed UTF-8 content is not 32 bytes of hex.
pub fn load_secret_key(path: impl AsRef<Path>) -> anyhow::Result<SecretKey> {
    let path = path.as_ref();
    let file = File::open(path).with_context(|| format!("open secret key {}", path.display()))?;
    let mut buf = Vec::with_capacity(128);
    file.take(MAX_SECRET_KEY_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("read secret key {}", path.display()))?;
    if buf.len() > MAX_SECRET_KEY_BYTES {
        bail!(
            "secret key file {} exceeds {MAX_SECRET_KEY_BYTES} bytes",
            path.display()
        );
    }
    let raw = std::str::from_utf8(&buf)
        .with_context(|| format!("secret key file {} is not valid UTF-8", path.display()))?;
    let bytes = hex::decode(raw.trim())
        .with_context(|| format!("decode hex secret key {}", path.display()))?;
    let array: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
        anyhow::anyhow!("expected 32-byte secret key, got {} bytes", v.len())
    })?;
    Ok(SecretKey::from_bytes(&array))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_edge_config(origins: Vec<OriginPeerConfig>) -> EdgeConfig {
        EdgeConfig {
            http_listen: vec!["127.0.0.1:0".parse().expect("valid addr")],
            https_listen: vec!["127.0.0.1:0".parse().expect("valid addr")],
            quic_port: 0,
            max_connections: 16,
            max_handshakes: 8,
            handshake_timeout_ms: 1000,
            idle_timeout_secs: 60,
            origins,
        }
    }

    #[test]
    fn routing_table_normalizes_and_rejects_invalid_domains() {
        let id1 = SecretKey::generate().public();
        let id2 = SecretKey::generate().public();

        let cfg = test_edge_config(vec![OriginPeerConfig {
            name: "carbon".to_owned(),
            endpoint_id: id1,
            domains: vec!["WWW.Example.COM".to_owned()],
        }]);
        let table = cfg.build_routing_table().expect("valid config");
        assert!(table.has_domain("www.example.com"));
        assert_eq!(table.origin_for_domain("www.example.com"), Some(id1));
        assert_eq!(table.origin_name(id1), Some("carbon"));

        let dup = test_edge_config(vec![
            OriginPeerConfig {
                name: "a".to_owned(),
                endpoint_id: id1,
                domains: vec!["example.com".to_owned()],
            },
            OriginPeerConfig {
                name: "b".to_owned(),
                endpoint_id: id2,
                domains: vec!["EXAMPLE.COM".to_owned()],
            },
        ]);
        assert!(dup.build_routing_table().is_err());

        for bad in [
            "",
            ".example.com",
            "example.com.",
            "example.com:443",
            "a/b",
            "a b",
        ] {
            let bad_cfg = test_edge_config(vec![OriginPeerConfig {
                name: "a".to_owned(),
                endpoint_id: id1,
                domains: vec![bad.to_owned()],
            }]);
            assert!(
                bad_cfg.build_routing_table().is_err(),
                "expected error for domain {bad:?}"
            );
        }
    }

    #[test]
    fn load_secret_key_roundtrips_and_enforces_size_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let secret = SecretKey::generate();
        let expected_id = secret.public();

        let valid_path = dir.path().join("valid.hex");
        std::fs::write(&valid_path, format!("{}\n", hex::encode(secret.to_bytes())))
            .expect("write valid key");
        let loaded = load_secret_key(&valid_path).expect("load valid key");
        assert_eq!(loaded.public(), expected_id);

        let oversized_path = dir.path().join("big.hex");
        std::fs::write(&oversized_path, vec![b'a'; MAX_SECRET_KEY_BYTES + 1])
            .expect("write oversized key");
        assert!(load_secret_key(&oversized_path).is_err());
    }
}
