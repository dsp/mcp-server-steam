//! Random secrets and the few hash constructions the flow needs.
//!
//! Everything secret here is 256 bits from the operating system, encoded as
//! unpadded base64url, and reaches storage only as a hash.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The operating system could not provide randomness. Nothing can be issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the operating system's random source is unavailable")]
pub(crate) struct RandomUnavailable;

/// `prefix` followed by 256 random bits (43 base64url characters).
///
/// The prefixes (`smcp_at_`, `smcp_rt_`, `smcp_ac_`) make a leaked secret
/// recognisable to secret scanners and tell the kinds apart in a bug report
/// without revealing anything.
pub(crate) fn random_secret(prefix: &str) -> Result<String, RandomUnavailable> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| RandomUnavailable)?;
    let mut secret = String::with_capacity(prefix.len() + 43);
    secret.push_str(prefix);
    URL_SAFE_NO_PAD.encode_string(bytes, &mut secret);
    Ok(secret)
}

/// Whether `text` has the shape of a secret from [`random_secret`] with
/// this prefix. Anything else cannot be one and is refused without a
/// lookup, which keeps guesses and garbage cheap.
pub(crate) fn is_secret_shaped(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|random| random.len() == 43 && random.bytes().all(is_base64url))
}

/// A random identifier that is not itself a credential: 192 bits, 32
/// base64url characters.
pub(crate) fn random_id() -> Result<String, RandomUnavailable> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|_| RandomUnavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Whether `text` could be an identifier from [`random_id`].
pub(crate) fn is_random_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(is_base64url)
}

pub(crate) fn is_base64url(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

/// SHA-256 over the parts, each preceded by its length, under a label.
///
/// The length prefixes make the input unambiguous: no two different lists
/// of parts hash the same bytes. The label separates the uses, so a value
/// derived for one purpose is never valid for another.
pub(crate) fn derive(label: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in std::iter::once(&label).chain(parts) {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

/// Compares two strings without revealing where they differ.
pub(crate) fn constant_time_eq(left: &str, right: &str) -> bool {
    left.as_bytes().ct_eq(right.as_bytes()).into()
}

/// Whether `challenge` has the shape of an S256 code challenge: the
/// base64url encoding of a SHA-256 digest is exactly 43 characters.
pub(crate) fn is_s256_challenge(challenge: &str) -> bool {
    challenge.len() == 43 && challenge.bytes().all(is_base64url)
}

/// Whether `verifier` is a well-formed PKCE code verifier (RFC 7636,
/// section 4.1): 43 to 128 unreserved characters.
pub(crate) fn is_code_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// PKCE S256: `BASE64URL(SHA256(verifier)) == challenge`.
pub(crate) fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    constant_time_eq(&computed, challenge)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn secrets_are_long_random_and_prefixed() {
        let secrets: HashSet<String> = (0..500)
            .map(|_| random_secret("smcp_at_").expect("random"))
            .collect();
        assert_eq!(secrets.len(), 500);
        for secret in &secrets {
            let random = secret.strip_prefix("smcp_at_").expect("prefix");
            assert_eq!(random.len(), 43, "256 bits");
            assert!(random.bytes().all(is_base64url), "{secret}");
        }
    }

    #[test]
    fn secrets_have_a_checkable_shape() {
        let secret = random_secret("smcp_at_").expect("random");
        assert!(is_secret_shaped(&secret, "smcp_at_"));
        assert!(!is_secret_shaped(&secret, "smcp_rt_"), "another kind");
        assert!(!is_secret_shaped(&secret[..50], "smcp_at_"));
        assert!(!is_secret_shaped(&format!("{secret}A"), "smcp_at_"));
        assert!(!is_secret_shaped(
            &secret.replace("smcp_at_", "SMCP_AT_"),
            "smcp_at_"
        ));
        let odd = format!("smcp_at_{}", "+".repeat(43));
        assert!(!is_secret_shaped(&odd, "smcp_at_"));
        assert!(!is_secret_shaped("", "smcp_at_"));
    }

    #[test]
    fn ids_have_a_checkable_shape() {
        let id = random_id().expect("random");
        assert!(is_random_id(&id), "{id}");
        assert_ne!(id, random_id().expect("random"));
        for bad in [
            "",
            "short",
            &id[1..],
            &format!("{id}x"),
            &id.replace(|_: char| true, "/"),
        ] {
            assert!(!is_random_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn pkce_follows_the_rfc_7636_example() {
        // Appendix B of RFC 7636.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(is_code_verifier(verifier));
        assert!(is_s256_challenge(challenge));
        assert!(pkce_matches(verifier, challenge));
        assert!(!pkce_matches(verifier, verifier), "plain is not accepted");
        assert!(!pkce_matches(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXl",
            challenge
        ));
    }

    #[test]
    fn verifier_and_challenge_shapes_are_strict() {
        assert!(!is_code_verifier(&"a".repeat(42)));
        assert!(is_code_verifier(&"a".repeat(43)));
        assert!(is_code_verifier(&"a-._~Z9".repeat(18)));
        assert!(!is_code_verifier(&"a".repeat(129)));
        assert!(!is_code_verifier(&format!("{}+", "a".repeat(43))));
        assert!(!is_code_verifier(&format!("{} ", "a".repeat(43))));
        assert!(!is_s256_challenge(&"a".repeat(42)));
        assert!(!is_s256_challenge(&"a".repeat(44)));
        assert!(!is_s256_challenge(&format!("{}=", "a".repeat(42))));
    }

    #[test]
    fn derivation_separates_labels_and_part_boundaries() {
        let base = derive("consent", &["tx", "secret"]);
        assert_eq!(base, derive("consent", &["tx", "secret"]));
        assert_eq!(base.len(), 43);
        assert_ne!(base, derive("cookie", &["tx", "secret"]));
        assert_ne!(base, derive("consent", &["txs", "ecret"]));
        assert_ne!(base, derive("consent", &["tx", "secret", ""]));
        assert_ne!(base, derive("consent", &["txsecret"]));
    }

    #[test]
    fn comparison_is_exact() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(!constant_time_eq("", "a"));
    }
}
