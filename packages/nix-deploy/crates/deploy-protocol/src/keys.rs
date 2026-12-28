//! Ed25519 Iroh key generation, hex encoding, and file loading.

use std::io::Read;
use std::path::Path;

use iroh_base::{EndpointId, SecretKey};

use crate::ProtocolError;

const MAX_SECRET_KEY_BYTES: usize = 4096;

/// Generate a fresh Ed25519 Iroh keypair.
#[must_use]
pub fn generate_keypair() -> (SecretKey, EndpointId) {
    let secret = SecretKey::generate();
    let id = secret.public();
    (secret, id)
}

/// Encode a [`SecretKey`] as a 64-character lowercase hex string.
#[must_use]
pub fn encode_secret_key(secret: &SecretKey) -> String {
    hex::encode(secret.to_bytes())
}

/// Parse a [`SecretKey`] from a trimmed 64-character hex string.
///
/// # Errors
/// Returns [`ProtocolError::InvalidKey`] if `raw` is not valid 32-byte hex.
pub fn parse_secret_key(raw: &str) -> Result<SecretKey, ProtocolError> {
    let bytes = hex::decode(raw.trim())
        .map_err(|err| ProtocolError::InvalidKey(format!("invalid hex secret key: {err}")))?;
    let array: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
        ProtocolError::InvalidKey(format!(
            "expected 32-byte secret key, got {} bytes",
            v.len()
        ))
    })?;
    Ok(SecretKey::from_bytes(&array))
}

/// Load a hex-encoded [`SecretKey`] from `path`.
///
/// # Errors
/// Returns [`ProtocolError`] if reading the file, enforcing the 4 KiB size cap,
/// or parsing the hex key fails.
pub fn load_secret_key(path: impl AsRef<Path>) -> Result<SecretKey, ProtocolError> {
    let path = path.as_ref();
    let file = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(128);
    file.take(MAX_SECRET_KEY_BYTES as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_SECRET_KEY_BYTES {
        return Err(ProtocolError::InvalidKey(format!(
            "secret key file {} exceeds {MAX_SECRET_KEY_BYTES} bytes",
            path.display()
        )));
    }
    let raw = std::str::from_utf8(&buf)
        .map_err(|err| ProtocolError::InvalidKey(format!("secret key file is not UTF-8: {err}")))?;
    parse_secret_key(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_secret_key_preserves_io_and_enforces_size_cap() {
        let missing = std::env::temp_dir().join("nix-deploy-definitely-missing-key-file");
        let _ = std::fs::remove_file(&missing);
        let err = load_secret_key(&missing).expect_err("missing file must error");
        assert!(
            matches!(err, ProtocolError::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound),
            "expected Io(NotFound), got {err:?}"
        );

        let oversized = std::env::temp_dir().join(format!(
            "nix-deploy-oversized-key-{}.hex",
            std::process::id()
        ));
        std::fs::write(&oversized, vec![b'a'; MAX_SECRET_KEY_BYTES + 1]).expect("write oversized");
        let err = load_secret_key(&oversized).expect_err("oversized file must error");
        let _ = std::fs::remove_file(&oversized);
        assert!(matches!(err, ProtocolError::InvalidKey(_)), "got {err:?}");

        let (secret, id) = generate_keypair();
        let valid =
            std::env::temp_dir().join(format!("nix-deploy-valid-key-{}.hex", std::process::id()));
        std::fs::write(&valid, format!("{}\n", encode_secret_key(&secret))).expect("write valid");
        let loaded = load_secret_key(&valid).expect("load valid key");
        let _ = std::fs::remove_file(&valid);
        assert_eq!(loaded.public(), id);
    }
}
