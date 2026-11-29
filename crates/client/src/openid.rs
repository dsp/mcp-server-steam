//! "Sign in through Steam": OpenID 2.0 against Steam Community.
//!
//! Steam is an OpenID 2.0 provider with no client registration, no secrets
//! and no tokens. A sign-in proves exactly one thing, the visitor's
//! steamid64, and it proves it only if the relying party checks the
//! assertion carefully. Generic OpenID libraries have repeatedly got this
//! wrong for Steam (trusting the endpoint named in the response, or
//! matching the id with an unanchored pattern), each time letting anyone
//! sign in as anyone. This module therefore does not implement OpenID in
//! general. It implements Steam's one flow, with every value that Steam
//! always sends compared against a constant.
//!
//! What the caller still has to do, because it needs state this crate does
//! not have:
//!
//! - Put an unguessable `state` value in `return_to`, bound to the browser
//!   session, and pass that exact URL to [`OpenIdVerifier::verify`]. OpenID
//!   2.0 has no protection of its own against login CSRF.
//! - Record [`VerifiedLogin::nonce`] and reject a nonce seen before. The
//!   verifier bounds how old a nonce may be ([`NONCE_MAX_AGE`]), so nonces
//!   only need to be remembered for that long (twice that, to cover clock
//!   skew in both directions).
//! - Never log the callback parameters.

use std::sync::Arc;
use std::time::Duration;

use steam_mcp_core::ports::Clock;
use steam_mcp_core::{Error, SteamId};
use url::Url;

use crate::http::{HttpConfig, RateLimit, Request, RetryPolicy, Upstream};

/// Steam's OpenID provider endpoint: where the browser is sent, and the
/// only value accepted in `openid.op_endpoint`.
pub const STEAM_OPENID_ENDPOINT: &str = "https://steamcommunity.com/openid/login";

/// How far a response nonce's timestamp may be from the current time.
pub const NONCE_MAX_AGE: Duration = Duration::from_secs(300);

const NAMESPACE: &str = "http://specs.openid.net/auth/2.0";
const IDENTIFIER_SELECT: &str = "http://specs.openid.net/auth/2.0/identifier_select";
const CLAIMED_ID_PREFIX: &str = "https://steamcommunity.com/openid/id/";

/// The fields Steam signs, in the order Steam lists them. Requiring exactly
/// this list means the signature is known to cover the claimed id, the
/// return URL and the nonce.
const SIGNED_FIELDS: &str =
    "signed,op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle";

/// Verification should not hold a browser redirect open for long.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(6);

/// Builds the URL to redirect the browser to.
///
/// `realm` is the origin Steam shows the user on its consent page.
/// `return_to` is the callback, which must be under `realm` and should have
/// a non-empty path and carry the caller's `state` value. Pass the same
/// `return_to` to [`OpenIdVerifier::verify`].
pub fn authorization_url(realm: &Url, return_to: &Url) -> Url {
    let mut url = Url::parse(STEAM_OPENID_ENDPOINT).expect("the endpoint constant is a valid URL");
    url.query_pairs_mut()
        .append_pair("openid.ns", NAMESPACE)
        .append_pair("openid.mode", "checkid_setup")
        // "identifier_select" asks Steam to tell us who signed in, instead
        // of us naming an account up front.
        .append_pair("openid.claimed_id", IDENTIFIER_SELECT)
        .append_pair("openid.identity", IDENTIFIER_SELECT)
        .append_pair("openid.return_to", return_to.as_str())
        .append_pair("openid.realm", realm.as_str());
    url
}

/// Why an assertion was not accepted. None of these is retryable with the
/// same callback; the user has to start the sign-in again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Rejection {
    #[error("a required OpenID parameter is missing: {0}")]
    MissingField(&'static str),
    #[error("an OpenID parameter was sent more than once: {0}")]
    DuplicateField(&'static str),
    #[error("the response is not a positive OpenID 2.0 assertion")]
    NotAnAssertion,
    #[error("the assertion names an identity provider other than Steam")]
    WrongEndpoint,
    #[error("the claimed identity is not a Steam account URL")]
    MalformedClaimedId,
    #[error("the signature does not cover exactly the fields Steam signs")]
    UnexpectedSignedFields,
    #[error("the assertion was issued for a different return URL")]
    ReturnToMismatch,
    #[error("the response nonce is malformed")]
    MalformedNonce,
    #[error("the assertion is too old or from the future")]
    StaleNonce,
    #[error("Steam did not confirm the assertion")]
    NotConfirmed,
}

/// Failure to verify a sign-in.
#[derive(Debug, thiserror::Error)]
pub enum OpenIdError {
    /// The assertion is forged, replayed, malformed or expired.
    #[error("Steam sign-in rejected: {0}")]
    Rejected(#[from] Rejection),
    /// Steam could not be asked. The assertion may be genuine, but it
    /// cannot be accepted; the user should try signing in again.
    #[error("Steam sign-in could not be verified: {0}")]
    Unavailable(#[source] Error),
}

impl From<OpenIdError> for Error {
    fn from(error: OpenIdError) -> Self {
        match error {
            OpenIdError::Rejected(reason) => {
                Error::InvalidInput(format!("Steam sign-in rejected: {reason}"))
            }
            OpenIdError::Unavailable(error) => error,
        }
    }
}

/// A sign-in that Steam confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLogin {
    pub steam_id: SteamId,
    /// The assertion's `openid.response_nonce`. The caller must make sure
    /// each nonce is accepted at most once.
    pub nonce: String,
}

/// Verifies callbacks from Steam's OpenID provider.
pub struct OpenIdVerifier {
    steam: Upstream,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for OpenIdVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenIdVerifier")
            .field("steam", &self.steam)
            .finish_non_exhaustive()
    }
}

impl OpenIdVerifier {
    /// A verifier that asks Steam Community itself.
    pub fn new(clock: Arc<dyn Clock>) -> Result<Self, Error> {
        let endpoint =
            Url::parse(STEAM_OPENID_ENDPOINT).expect("the endpoint constant is a valid URL");
        Self::at(endpoint, clock)
    }

    /// A verifier that sends its confirmation request to `endpoint` instead
    /// of Steam, for tests with a mock server. `openid.op_endpoint` in the
    /// callback must still name the real Steam endpoint.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_endpoint_for_tests(endpoint: Url, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        Self::at(endpoint, clock)
    }

    fn at(endpoint: Url, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        let config = HttpConfig {
            request_timeout: VERIFY_TIMEOUT,
            // The confirmation is never repeated: Steam is believed to
            // refuse a second check of the same nonce, so a retry after an
            // ambiguous failure could turn a genuine sign-in into a
            // rejection. Failing as "unavailable" lets the user retry.
            retry: RetryPolicy::NONE,
            ..HttpConfig::default()
        };
        let steam = Upstream::new(
            "Steam OpenID",
            endpoint,
            RateLimit::STEAM_COMMUNITY,
            &config,
        )?;
        Ok(OpenIdVerifier { steam, clock })
    }

    /// Checks the query parameters of a callback request.
    ///
    /// `callback_params` are all decoded query parameters of the request,
    /// in any order; parameters outside the `openid.` namespace (such as
    /// the caller's `state`) are ignored. `expected_return_to` is the URL
    /// that was given to [`authorization_url`] for this sign-in, taken from
    /// the server's own configuration and session, never rebuilt from the
    /// incoming request.
    ///
    /// Everything is checked locally first, in the order of the published
    /// advisories for Steam OpenID integrations, and Steam is only asked
    /// about assertions that pass.
    pub async fn verify(
        &self,
        callback_params: &[(String, String)],
        expected_return_to: &Url,
    ) -> Result<VerifiedLogin, OpenIdError> {
        let field = |name: &'static str| -> Result<&str, Rejection> {
            let mut values = callback_params
                .iter()
                .filter(|(key, _)| key.strip_prefix("openid.") == Some(name))
                .map(|(_, value)| value.as_str());
            let value = values.next().ok_or(Rejection::MissingField(name))?;
            // A second copy could make Steam check one value while we read
            // the other.
            if values.next().is_some() {
                return Err(Rejection::DuplicateField(name));
            }
            Ok(value)
        };

        if field("mode")? != "id_res" || field("ns")? != NAMESPACE {
            return Err(Rejection::NotAnAssertion.into());
        }
        // Compared with the constant, and the confirmation request below
        // goes to our own configured endpoint: the response never gets to
        // choose who vouches for it.
        if field("op_endpoint")? != STEAM_OPENID_ENDPOINT {
            return Err(Rejection::WrongEndpoint.into());
        }
        let claimed_id = field("claimed_id")?;
        if field("identity")? != claimed_id {
            return Err(Rejection::MalformedClaimedId.into());
        }
        let steam_id = steam_id_from_claimed_id(claimed_id).ok_or(Rejection::MalformedClaimedId)?;
        if field("signed")? != SIGNED_FIELDS {
            return Err(Rejection::UnexpectedSignedFields.into());
        }
        if field("return_to")? != expected_return_to.as_str() {
            return Err(Rejection::ReturnToMismatch.into());
        }
        let nonce = field("response_nonce")?;
        let issued_at = nonce_time(nonce).ok_or(Rejection::MalformedNonce)?;
        if self.clock.now().abs_diff(issued_at) > NONCE_MAX_AGE.as_secs() {
            return Err(Rejection::StaleNonce.into());
        }
        field("assoc_handle")?;
        field("sig")?;

        // Steam re-computes the signature over the values it is sent, so
        // every `openid.*` parameter is echoed unchanged; only the mode
        // differs.
        let form: Vec<(String, String)> = callback_params
            .iter()
            .filter(|(key, _)| key.starts_with("openid."))
            .map(|(key, value)| match key.as_str() {
                "openid.mode" => (key.clone(), "check_authentication".to_owned()),
                _ => (key.clone(), value.clone()),
            })
            .collect();
        let reply = self
            .steam
            .send(&Request::post("").form(form))
            .await
            .map_err(OpenIdError::Unavailable)?;
        match reply.status() {
            200 => {}
            // Steam throttles this endpoint with either code.
            403 | 429 => {
                return Err(OpenIdError::Unavailable(Error::RateLimited {
                    service: self.steam.service(),
                    retry_after: None,
                }));
            }
            _ => return Err(OpenIdError::Unavailable(reply.status_error(None))),
        }
        if !confirms(reply.body()) {
            return Err(Rejection::NotConfirmed.into());
        }

        Ok(VerifiedLogin {
            steam_id,
            nonce: nonce.to_owned(),
        })
    }
}

/// Extracts the account from a claimed id.
///
/// Equivalent to the fully anchored pattern
/// `^https://steamcommunity\.com/openid/id/(7656119\d{10})/?$`, written out
/// by hand so the anchoring cannot be lost: the prefix must be the whole
/// start of the string, and what follows must be exactly one steamid64.
fn steam_id_from_claimed_id(claimed_id: &str) -> Option<SteamId> {
    let id = claimed_id.strip_prefix(CLAIMED_ID_PREFIX)?;
    let id = id.strip_suffix('/').unwrap_or(id);
    // `SteamId`'s parser accepts exactly 17 ASCII digits in the range of
    // individual accounts: no sign, no whitespace, no other digits.
    id.parse().ok()
}

/// The time a response nonce was issued. OpenID 2.0 nonces start with a UTC
/// timestamp in the form `2026-11-29T12:00:00Z`, followed by characters
/// that make them unique.
fn nonce_time(nonce: &str) -> Option<i64> {
    let timestamp = nonce.get(..20)?;
    let well_formed = timestamp
        .bytes()
        .enumerate()
        .all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            10 => byte == b'T',
            13 | 16 => byte == b':',
            19 => byte == b'Z',
            _ => byte.is_ascii_digit(),
        });
    if !well_formed {
        return None;
    }
    timestamp
        .parse::<jiff::Timestamp>()
        .ok()
        .map(jiff::Timestamp::as_second)
}

/// Reads the provider's `key:value` lines and accepts only an unambiguous
/// positive answer.
fn confirms(body: &str) -> bool {
    let values = |wanted: &str| -> Vec<&str> {
        body.lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| *key == wanted)
            .map(|(_, value)| value)
            .collect()
    };
    values("ns") == [NAMESPACE] && values("is_valid") == ["true"]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claimed_id_must_be_exactly_a_steam_account_url() {
        let id = "76561197960287930";
        let ok = |text: &str| steam_id_from_claimed_id(text).map(|id| id.to_string());
        assert_eq!(ok(&format!("{CLAIMED_ID_PREFIX}{id}")).as_deref(), Some(id));
        assert_eq!(
            ok(&format!("{CLAIMED_ID_PREFIX}{id}/")).as_deref(),
            Some(id)
        );

        for forged in [
            // Wrong scheme, host or path.
            format!("http://steamcommunity.com/openid/id/{id}"),
            format!("https://steamcommunity.com.evil.example/openid/id/{id}"),
            format!("https://evil.example/https://steamcommunity.com/openid/id/{id}"),
            format!("https://steamcommunity.com@evil.example/openid/id/{id}"),
            format!("https://STEAMCOMMUNITY.com/openid/id/{id}"),
            format!("https://steamcommunity.com/openid/id/../id/{id}"),
            format!(" {CLAIMED_ID_PREFIX}{id}"),
            // Anything after the id.
            format!("{CLAIMED_ID_PREFIX}{id}//"),
            format!("{CLAIMED_ID_PREFIX}{id}/x"),
            format!("{CLAIMED_ID_PREFIX}{id}?x=1"),
            format!("{CLAIMED_ID_PREFIX}{id}#x"),
            format!("{CLAIMED_ID_PREFIX}{id}\n"),
            format!("{CLAIMED_ID_PREFIX}{id} "),
            format!("{CLAIMED_ID_PREFIX}{id}0"),
            // Not one well-formed individual steamid64.
            format!("{CLAIMED_ID_PREFIX}+6561197960287930"),
            format!("{CLAIMED_ID_PREFIX}7656119796028793"),
            format!("{CLAIMED_ID_PREFIX}103582791429521408"),
            format!("{CLAIMED_ID_PREFIX}٧٦٥٦١١٩٧٩٦٠٢٨٧٩٣٠"),
            format!("{CLAIMED_ID_PREFIX}0x110000100000001"),
            format!("{CLAIMED_ID_PREFIX}{id}/{id}"),
            CLAIMED_ID_PREFIX.to_owned(),
            String::new(),
        ] {
            assert_eq!(ok(&forged), None, "accepted {forged:?}");
        }
    }

    #[test]
    fn nonce_timestamp_must_be_in_the_exact_format() {
        assert_eq!(nonce_time("1970-01-01T00:01:40Zabc"), Some(100));
        assert_eq!(nonce_time("2026-11-29T12:00:00Z"), Some(1_795_953_600));
        for bad in [
            "",
            "2026-11-29T12:00:00",
            "2026-11-29 12:00:00Zabc",
            "2026-11-29T12:00:00+00:00",
            "2026-13-29T12:00:00Zabc",
            "2026-11-29T12:00:0ZZabc",
            "not-a-nonce-at-all-1234567890",
            "２０２６-11-29T12:00:00Z",
        ] {
            assert_eq!(nonce_time(bad), None, "accepted {bad:?}");
        }
    }

    #[test]
    fn only_an_unambiguous_yes_confirms() {
        let ns = format!("ns:{NAMESPACE}\n");
        assert!(confirms(&format!("{ns}is_valid:true\n")));
        assert!(confirms(&format!("is_valid:true\r\n{ns}")));
        for no in [
            format!("{ns}is_valid:false\n"),
            format!("{ns}is_valid:True\n"),
            format!("{ns}is_valid: true\n"),
            format!("{ns}is_valid:true \n"),
            format!("{ns}is_valid:false\nis_valid:true\n"),
            format!("{ns}is_valid:true\nis_valid:false\n"),
            format!("{ns}xis_valid:true\n"),
            "is_valid:true\n".to_owned(),
            "ns:http://example.com/\nis_valid:true\n".to_owned(),
            ns.clone(),
            "<html>is_valid:true</html>".to_owned(),
            String::new(),
        ] {
            assert!(!confirms(&no), "accepted {no:?}");
        }
    }

    #[test]
    fn authorization_url_asks_steam_to_identify_the_user() {
        let realm = Url::parse("https://advisor.example").expect("url");
        let return_to =
            Url::parse("https://advisor.example/auth/steam/callback?state=abc%20d").expect("url");
        let url = authorization_url(&realm, &return_to);
        assert!(
            url.as_str()
                .starts_with("https://steamcommunity.com/openid/login?")
        );
        let params: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(params.len(), 6);
        assert_eq!(params["openid.ns"], NAMESPACE);
        assert_eq!(params["openid.mode"], "checkid_setup");
        assert_eq!(params["openid.claimed_id"], IDENTIFIER_SELECT);
        assert_eq!(params["openid.identity"], IDENTIFIER_SELECT);
        assert_eq!(params["openid.realm"], "https://advisor.example/");
        // The exact string that `verify` will later compare against.
        assert_eq!(params["openid.return_to"], return_to.as_str());
    }
}
