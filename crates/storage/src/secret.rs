//! Hashes of bearer secrets.

use std::fmt;

use sha2::{Digest, Sha256};

/// The SHA-256 of a bearer secret (authorization code, access token,
/// refresh token).
///
/// The auth store accepts only this type where a secret is persisted or
/// looked up, and the only way to build one is to hash, so a plaintext
/// secret cannot reach the database by accident. A stolen database file
/// then yields nothing that can be presented to the server.
///
/// A plain unsalted hash is the right tool here because the secrets are
/// long random strings: there is nothing to brute-force, and the hash must
/// be deterministic to serve as the lookup key. Because lookup happens by
/// index on the full digest, no secret-dependent comparison runs in
/// application code.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SecretHash([u8; 32]);

impl SecretHash {
    /// Hashes a secret.
    pub fn of(secret: impl AsRef<[u8]>) -> Self {
        SecretHash(Sha256::digest(secret.as_ref()).into())
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Shows a short prefix only: enough to correlate log lines, too little to
/// be mistaken for something worth copying.
impl fmt::Debug for SecretHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretHash(")?;
        for byte in &self.0[..4] {
            write!(f, "{byte:02x}")?;
        }
        f.write_str("..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashing_is_sha256() {
        // Test vector from FIPS 180-2, appendix B.1.
        let hash = SecretHash::of("abc");
        assert_eq!(
            hash.as_bytes()[..8],
            [0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea]
        );
        assert_eq!(hash, SecretHash::of(b"abc"));
        assert_ne!(hash, SecretHash::of("abd"));
    }

    #[test]
    fn debug_output_is_truncated() {
        assert_eq!(
            format!("{:?}", SecretHash::of("abc")),
            "SecretHash(ba7816bf..)"
        );
    }
}
