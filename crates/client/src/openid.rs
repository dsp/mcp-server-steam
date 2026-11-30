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
//! # What the caller must do
//!
//! [`OpenIdVerifier::verify`] cannot make a sign-in safe on its own. It
//! needs state this crate does not have, and it spends a budget that all
//! users share. A caller that skips any of the following has a broken
//! sign-in, however carefully the assertion itself is checked:
//!
//! 1. **Bind the sign-in to the browser, and check that before calling
//!    `verify`.** Put an unguessable, single-use `state` value in
//!    `return_to`, remember it server-side together with a cookie or other
//!    secret held by the browser that started the sign-in, and when the
//!    callback arrives look the `state` up, compare the browser's secret,
//!    and reject the request if either is missing or wrong. OpenID 2.0 has
//!    no protection of its own against login CSRF. Only then call `verify`,
//!    with the exact `return_to` that was stored for that `state`, never
//!    one rebuilt from the incoming request.
//!
//!    This gate is also what protects the verification budget. Every call
//!    that passes the local checks costs one request to Steam, drawn from
//!    one budget for the whole server (see below). A callback without a
//!    pending sign-in behind it must never reach `verify`: otherwise anyone
//!    can use up the budget with made-up callbacks and lock real users out.
//!    Consume the pending sign-in when its callback arrives, so each one
//!    buys at most one verification.
//! 2. **Accept each nonce once.** Record [`VerifiedLogin::nonce`] in a
//!    store shared by all instances of the server and reject a nonce that
//!    is already there. The verifier bounds the timestamp in a nonce to
//!    between [`NONCE_MAX_AGE`] in the past and [`NONCE_MAX_CLOCK_SKEW`] in
//!    the future, so a nonce must be remembered for [`NONCE_RETENTION`]
//!    after it was accepted; forgetting it sooner allows a replay.
//! 3. **Never log the callback parameters.** They are a bearer credential
//!    until the nonce has been recorded.
//!
//! # The verification budget
//!
//! Requests to Steam are rate limited per verifier
//! ([`RateLimit::STEAM_COMMUNITY`] unless [`OpenIdVerifier::with_limit`]
//! says otherwise). Everything that can be checked without Steam is
//! checked first and costs nothing, so malformed forgeries never touch the
//! budget; well-formed ones do, which is why the gate in point 1 matters.
//! When the budget is exhausted, or Steam itself throttles, `verify` fails
//! with [`OpenIdError::Unavailable`]: [`OpenIdError::is_throttled`] says
//! so, [`OpenIdError::throttled_by_own_budget`] tells the two apart, and
//! [`OpenIdError::retry_after`] says when to try again. The assertion was
//! not judged; the user can simply sign in again.

use std::sync::Arc;
use std::time::Duration;

use steam_mcp_core::ports::Clock;
use steam_mcp_core::{Error, SteamId};
use url::Url;

use crate::http::{self, HttpConfig, RateLimit, Request, RetryPolicy, Upstream};

/// Steam's OpenID provider endpoint: where the browser is sent, and the
/// only value accepted in `openid.op_endpoint`.
pub const STEAM_OPENID_ENDPOINT: &str = "https://steamcommunity.com/openid/login";

/// How far in the past a response nonce's timestamp may lie.
pub const NONCE_MAX_AGE: Duration = Duration::from_secs(300);

/// How far in the future a response nonce's timestamp may lie, to allow
/// for this server's clock running behind Steam's.
pub const NONCE_MAX_CLOCK_SKEW: Duration = Duration::from_secs(60);

/// How long the caller must remember an accepted nonce: until an assertion
/// carrying it can no longer pass the timestamp check.
pub const NONCE_RETENTION: Duration =
    Duration::from_secs(NONCE_MAX_AGE.as_secs() + NONCE_MAX_CLOCK_SKEW.as_secs());

const NAMESPACE: &str = "http://specs.openid.net/auth/2.0";
const IDENTIFIER_SELECT: &str = "http://specs.openid.net/auth/2.0/identifier_select";
const CLAIMED_ID_PREFIX: &str = "https://steamcommunity.com/openid/id/";

/// The fields Steam signs, in the order Steam lists them. Requiring exactly
/// this list means the signature is known to cover the endpoint, the
/// claimed id, the identity, the return URL, the nonce and the association
/// handle.
const SIGNED_FIELDS: &str =
    "signed,op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle";

/// Every `openid.*` parameter of a positive assertion from Steam. A
/// callback must carry each of them exactly once and no other.
const ASSERTION_FIELDS: [&str; 10] = [
    "ns",
    "mode",
    "op_endpoint",
    "claimed_id",
    "identity",
    "return_to",
    "response_nonce",
    "assoc_handle",
    "signed",
    "sig",
];

/// OpenID 2.0 limits a nonce and an association handle to 255 characters.
const MAX_TOKEN_CHARS: usize = 255;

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
    /// The callback carries a parameter in or near the `openid.` namespace
    /// that a Steam assertion does not have. It is refused rather than
    /// ignored: what Steam's parser would make of it is unknowable from
    /// here.
    #[error("the callback carries an OpenID parameter that Steam does not send")]
    UnexpectedField,
    #[error("an OpenID parameter has a malformed value: {0}")]
    MalformedField(&'static str),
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

impl OpenIdError {
    /// Whether the sign-in failed because verification is being rate
    /// limited, by Steam or by this server's own budget. An HTTP layer
    /// should answer 429 or 503 with a `Retry-After`, not "sign-in failed".
    pub fn is_throttled(&self) -> bool {
        matches!(self, OpenIdError::Unavailable(Error::RateLimited { .. }))
    }

    /// Whether it was this server's own verification budget that ran out,
    /// as opposed to Steam answering "too many requests". The first means
    /// the callback endpoint is being flooded or the budget is too small.
    pub fn throttled_by_own_budget(&self) -> bool {
        matches!(self, OpenIdError::Unavailable(error) if http::throttled_by_own_queue(error))
    }

    /// When trying again may work, if that is known.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            OpenIdError::Unavailable(Error::RateLimited { retry_after, .. }) => *retry_after,
            _ => None,
        }
    }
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
    /// A verifier that asks Steam Community itself, with the default
    /// verification budget ([`RateLimit::STEAM_COMMUNITY`]).
    pub fn new(clock: Arc<dyn Clock>) -> Result<Self, Error> {
        Self::with_limit(clock, RateLimit::STEAM_COMMUNITY)
    }

    /// Like [`OpenIdVerifier::new`] with an explicit verification budget:
    /// how many confirmation requests may go to Steam, and how long a
    /// callback may wait for one. See the module documentation for what
    /// the budget protects and what it cannot.
    pub fn with_limit(clock: Arc<dyn Clock>, limit: RateLimit) -> Result<Self, Error> {
        let endpoint =
            Url::parse(STEAM_OPENID_ENDPOINT).expect("the endpoint constant is a valid URL");
        Self::at(endpoint, clock, limit)
    }

    /// A verifier that sends its confirmation request to `endpoint` instead
    /// of Steam, for tests with a mock server. `openid.op_endpoint` in the
    /// callback must still name the real Steam endpoint.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_endpoint_for_tests(endpoint: Url, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        Self::at(endpoint, clock, RateLimit::STEAM_COMMUNITY)
    }

    /// [`OpenIdVerifier::with_endpoint_for_tests`] with an explicit budget.
    #[cfg(any(test, feature = "testing"))]
    pub fn with_endpoint_and_limit_for_tests(
        endpoint: Url,
        clock: Arc<dyn Clock>,
        limit: RateLimit,
    ) -> Result<Self, Error> {
        Self::at(endpoint, clock, limit)
    }

    fn at(endpoint: Url, clock: Arc<dyn Clock>, limit: RateLimit) -> Result<Self, Error> {
        let config = HttpConfig {
            request_timeout: VERIFY_TIMEOUT,
            // The confirmation is never repeated: Steam is believed to
            // refuse a second check of the same nonce, so a retry after an
            // ambiguous failure could turn a genuine sign-in into a
            // rejection. Failing as "unavailable" lets the user retry.
            retry: RetryPolicy::NONE,
            ..HttpConfig::default()
        };
        let steam = Upstream::new("Steam OpenID", endpoint, limit, &config)?;
        Ok(OpenIdVerifier { steam, clock })
    }

    /// Checks the query parameters of a callback request.
    ///
    /// Call this only for a callback that belongs to a pending sign-in of
    /// the browser that sent it (see the module documentation): each call
    /// that passes the local checks spends one request of a budget shared
    /// by every user.
    ///
    /// `callback_params` are all decoded query parameters of the request,
    /// in any order. Parameters outside the `openid` namespace (such as
    /// the caller's `state`) are ignored. Inside it, the callback must
    /// carry exactly the ten parameters of a Steam assertion, each once:
    /// a repeated, unknown or oddly spelled `openid` parameter is a
    /// rejection. `expected_return_to` is the URL that was given to
    /// [`authorization_url`] for this sign-in, taken from the server's own
    /// record of that sign-in, never rebuilt from the incoming request.
    ///
    /// Everything is checked locally first, in the order of the published
    /// advisories for Steam OpenID integrations, and Steam is only asked
    /// about assertions that pass. What Steam is sent is built from the
    /// checked values alone; nothing else from the callback is forwarded.
    pub async fn verify(
        &self,
        callback_params: &[(String, String)],
        expected_return_to: &Url,
    ) -> Result<VerifiedLogin, OpenIdError> {
        let assertion = Assertion::read(callback_params)?;
        let field = |name: &'static str| assertion.field(name);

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
        if !is_token(nonce) {
            return Err(Rejection::MalformedNonce.into());
        }
        let issued_at = nonce_time(nonce).ok_or(Rejection::MalformedNonce)?;
        let now = self.clock.now();
        let too_old = now.saturating_sub(issued_at) > NONCE_MAX_AGE.as_secs() as i64;
        let too_new = issued_at.saturating_sub(now) > NONCE_MAX_CLOCK_SKEW.as_secs() as i64;
        if too_old || too_new {
            return Err(Rejection::StaleNonce.into());
        }
        let assoc_handle = field("assoc_handle")?;
        if !is_token(assoc_handle) {
            return Err(Rejection::MalformedField("assoc_handle").into());
        }
        let sig = field("sig")?;
        if !is_signature(sig) {
            return Err(Rejection::MalformedField("sig").into());
        }

        // Steam re-computes the signature over the values it is sent. The
        // request is written out field by field from the values checked
        // above, so it holds exactly the signed fields plus what the
        // protocol needs, whatever else the callback contained. Only the
        // mode differs from the assertion.
        let form: Vec<(String, String)> = [
            ("openid.ns", NAMESPACE),
            ("openid.mode", "check_authentication"),
            ("openid.op_endpoint", STEAM_OPENID_ENDPOINT),
            ("openid.claimed_id", claimed_id),
            ("openid.identity", claimed_id),
            ("openid.return_to", expected_return_to.as_str()),
            ("openid.response_nonce", nonce),
            ("openid.assoc_handle", assoc_handle),
            ("openid.signed", SIGNED_FIELDS),
            ("openid.sig", sig),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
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

/// The `openid.*` parameters of a callback, known to be exactly the ones a
/// Steam assertion has, each at most once.
struct Assertion<'a>([Option<&'a str>; ASSERTION_FIELDS.len()]);

impl<'a> Assertion<'a> {
    fn read(callback_params: &'a [(String, String)]) -> Result<Self, Rejection> {
        let mut values = [None; ASSERTION_FIELDS.len()];
        for (key, value) in callback_params {
            let known = key
                .strip_prefix("openid.")
                .and_then(|name| ASSERTION_FIELDS.iter().position(|field| *field == name));
            match known {
                Some(index) => {
                    // A second copy could make Steam check one value while
                    // we read the other.
                    if values[index].replace(value.as_str()).is_some() {
                        return Err(Rejection::DuplicateField(ASSERTION_FIELDS[index]));
                    }
                }
                None if in_openid_namespace(key) => return Err(Rejection::UnexpectedField),
                None => {}
            }
        }
        Ok(Assertion(values))
    }

    fn field(&self, name: &'static str) -> Result<&'a str, Rejection> {
        ASSERTION_FIELDS
            .iter()
            .position(|field| *field == name)
            .and_then(|index| self.0[index])
            .ok_or(Rejection::MissingField(name))
    }
}

/// Whether a parameter name could be taken for an OpenID parameter by some
/// parser: `openid` in any letter case, after any leading whitespace or
/// control characters. Deliberately broad. Request parsers differ in how
/// they fold case, dots, spaces, brackets and NUL bytes, and a name that
/// one of them maps onto a signed field would let the provider check a
/// different value than the one read here.
fn in_openid_namespace(key: &str) -> bool {
    let name = key.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    name.get(..6)
        .is_some_and(|start| start.eq_ignore_ascii_case("openid"))
}

/// A nonce or association handle as OpenID 2.0 defines them: 1 to 255
/// printable ASCII characters without spaces.
fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_CHARS
        && value.bytes().all(|b| b.is_ascii_graphic())
}

/// A Base64 signature of plausible length.
fn is_signature(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_CHARS
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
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
    fn anything_resembling_an_openid_parameter_is_in_the_namespace() {
        for key in [
            "openid.sig",
            "openid.claimed.id",
            "openid.",
            "openid",
            "OpenID.sig",
            "OPENID_SIG",
            " openid.sig",
            "\topenid.sig",
            "\0openid.sig",
            "openid[sig]",
            "openid%2Esig",
            "openidsig",
        ] {
            assert!(in_openid_namespace(key), "{key:?}");
        }
        for key in [
            "state",
            "",
            "open",
            "x.openid.sig",
            "my_openid",
            "ｏpenid.sig",
        ] {
            assert!(!in_openid_namespace(key), "{key:?}");
        }
    }

    #[test]
    fn tokens_and_signatures_must_be_plain() {
        assert!(is_token("1234567890"));
        assert!(is_token("2026-11-29T12:00:00ZYx8kPz1aQ=="));
        assert!(is_signature("W0u5DRbtHE1GG0ZKXjerUZDUGmc="));
        for bad in ["", "a b", "a\nb", "a\0", "é", &"x".repeat(256)] {
            assert!(!is_token(bad), "{bad:?}");
            assert!(!is_signature(bad), "{bad:?}");
        }
        assert!(!is_signature("abc&openid.mode=x"));
        assert!(!is_signature("abc-_"));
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
