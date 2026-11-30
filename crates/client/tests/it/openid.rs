//! Adversarial tests for "Sign in through Steam".
//!
//! Every forged or replayed assertion below must be rejected locally,
//! before Steam is asked anything: the mock server standing in for Steam
//! always answers `is_valid:true`, so a check that leaks through shows up
//! as an accepted login.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use steam_mcp_client::openid::{
    NONCE_MAX_AGE, NONCE_MAX_CLOCK_SKEW, NONCE_RETENTION, OpenIdError, OpenIdVerifier, Rejection,
    STEAM_OPENID_ENDPOINT, VerifiedLogin, authorization_url,
};
use steam_mcp_client::{RateLimit, Url};
use steam_mcp_core::Error;
use steam_mcp_core::testing::FixedClock;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NS: &str = "http://specs.openid.net/auth/2.0";
const SIGNED: &str = "signed,op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle";
const STEAM_ID: &str = "76561197960287930";
const VICTIM_ID: &str = "76561197960287931";
const NOW: &str = "2026-11-29T12:00:00Z";

fn now() -> i64 {
    NOW.parse::<jiff::Timestamp>()
        .expect("timestamp")
        .as_second()
}

fn return_to() -> Url {
    Url::parse("https://advisor.example/auth/steam/callback?state=k3J9xQ").expect("url")
}

fn claimed_id(steam_id: &str) -> String {
    format!("https://steamcommunity.com/openid/id/{steam_id}")
}

/// What a genuine redirect back from Steam carries.
fn genuine() -> Vec<(String, String)> {
    [
        // Our own parameter from `return_to`, followed by Steam's.
        ("state", "k3J9xQ".to_owned()),
        ("openid.ns", NS.to_owned()),
        ("openid.mode", "id_res".to_owned()),
        ("openid.op_endpoint", STEAM_OPENID_ENDPOINT.to_owned()),
        ("openid.claimed_id", claimed_id(STEAM_ID)),
        ("openid.identity", claimed_id(STEAM_ID)),
        ("openid.return_to", return_to().to_string()),
        ("openid.response_nonce", format!("{NOW}Yx8kPz1aQ==")),
        ("openid.assoc_handle", "1234567890".to_owned()),
        ("openid.signed", SIGNED.to_owned()),
        ("openid.sig", "W0u5DRbtHE1GG0ZKXjerUZDUGmc=".to_owned()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect()
}

fn with(mut params: Vec<(String, String)>, key: &str, value: &str) -> Vec<(String, String)> {
    let slot = params
        .iter_mut()
        .find(|(name, _)| name == key)
        .unwrap_or_else(|| panic!("{key} is not in the callback"));
    slot.1 = value.to_owned();
    params
}

fn without(mut params: Vec<(String, String)>, key: &str) -> Vec<(String, String)> {
    params.retain(|(name, _)| name != key);
    params
}

/// A stand-in for Steam that confirms whatever it is asked.
struct Steam {
    server: MockServer,
    verifier: OpenIdVerifier,
    clock: Arc<FixedClock>,
}

impl Steam {
    async fn answering(response: ResponseTemplate) -> Self {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/openid/login"))
            .respond_with(response)
            .mount(&server)
            .await;
        let clock = Arc::new(FixedClock::new(now()));
        let endpoint = Url::parse(&format!("{}/openid/login", server.uri())).expect("url");
        let verifier =
            OpenIdVerifier::with_endpoint_for_tests(endpoint, clock.clone()).expect("verifier");
        Steam {
            server,
            verifier,
            clock,
        }
    }

    async fn gullible() -> Self {
        Self::answering(
            ResponseTemplate::new(200).set_body_string(format!("ns:{NS}\nis_valid:true\n")),
        )
        .await
    }

    async fn verify(&self, params: &[(String, String)]) -> Result<VerifiedLogin, OpenIdError> {
        self.verifier.verify(params, &return_to()).await
    }

    /// Asserts that the assertion is refused for `reason` without Steam
    /// having been contacted.
    async fn refuses(&self, params: &[(String, String)], reason: Rejection) {
        match self.verify(params).await {
            Err(OpenIdError::Rejected(actual)) => {
                assert_eq!(actual, reason, "rejected for the wrong reason: {params:?}");
            }
            other => panic!("expected {reason:?}, got {other:?} for {params:?}"),
        }
        assert_eq!(self.calls().await, 0, "Steam was asked about {params:?}");
    }

    async fn calls(&self) -> usize {
        self.server
            .received_requests()
            .await
            .expect("recorded")
            .len()
    }
}

#[tokio::test]
async fn a_genuine_assertion_is_confirmed_with_steam_and_accepted() {
    let steam = Steam::gullible().await;

    let login = steam.verify(&genuine()).await.expect("accepted");
    assert_eq!(login.steam_id.to_string(), STEAM_ID);
    assert_eq!(login.nonce, format!("{NOW}Yx8kPz1aQ=="));

    // Steam re-checks the signature over what it is sent, so every openid
    // parameter must be echoed exactly, with only the mode replaced, and
    // nothing of ours added.
    let requests = steam.server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/x-www-form-urlencoded")
    );
    let sent: Vec<(String, String)> = url::form_urlencoded::parse(&requests[0].body)
        .into_owned()
        .collect();
    let expected: Vec<(String, String)> = with(
        without(genuine(), "state"),
        "openid.mode",
        "check_authentication",
    );
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn a_trailing_slash_on_the_claimed_id_is_tolerated() {
    let steam = Steam::gullible().await;
    let id = format!("{}/", claimed_id(STEAM_ID));
    let params = with(
        with(genuine(), "openid.claimed_id", &id),
        "openid.identity",
        &id,
    );
    let login = steam.verify(&params).await.expect("accepted");
    assert_eq!(login.steam_id.to_string(), STEAM_ID);
}

#[tokio::test]
async fn forged_claimed_ids_are_rejected() {
    let steam = Steam::gullible().await;
    let forgeries = [
        // Prefix tricks: the Steam URL is somewhere in the string, but the
        // string does not start with it.
        format!("https://evil.example/?u=https://steamcommunity.com/openid/id/{VICTIM_ID}"),
        format!("https://evil.example/https://steamcommunity.com/openid/id/{VICTIM_ID}"),
        format!("xhttps://steamcommunity.com/openid/id/{VICTIM_ID}"),
        format!(" https://steamcommunity.com/openid/id/{VICTIM_ID}"),
        // Look-alike hosts and schemes.
        format!("http://steamcommunity.com/openid/id/{VICTIM_ID}"),
        format!("https://steamcommunity.com.evil.example/openid/id/{VICTIM_ID}"),
        format!("https://steamcommunity.com@evil.example/openid/id/{VICTIM_ID}"),
        format!("https://evil-steamcommunity.com/openid/id/{VICTIM_ID}"),
        format!("https://steamcommunity.com:444/openid/id/{VICTIM_ID}"),
        format!("https://steamcommunity.com/openid/id/../../id/{VICTIM_ID}"),
        // Suffix tricks: a valid id followed by something else.
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}/../{STEAM_ID}"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}?id={STEAM_ID}"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}#"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}//"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}\n"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}%0a"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}1"),
        format!("https://steamcommunity.com/openid/id/{STEAM_ID}{VICTIM_ID}"),
        // Not a steamid64 of an individual account.
        "https://steamcommunity.com/openid/id/".to_owned(),
        "https://steamcommunity.com/openid/id/1".to_owned(),
        "https://steamcommunity.com/openid/id/-6561197960287930".to_owned(),
        "https://steamcommunity.com/openid/id/103582791429521408".to_owned(),
        "https://steamcommunity.com/openid/id/7656119796028793O".to_owned(),
        "https://steamcommunity.com/id/gaben".to_owned(),
        NS.to_owned() + "/identifier_select",
        String::new(),
    ];
    for forged in &forgeries {
        // The attacker controls both fields, so they are forged together.
        let params = with(
            with(genuine(), "openid.claimed_id", forged),
            "openid.identity",
            forged,
        );
        steam.refuses(&params, Rejection::MalformedClaimedId).await;
    }
}

#[tokio::test]
async fn claimed_id_and_identity_must_agree() {
    let steam = Steam::gullible().await;
    let victim = claimed_id(VICTIM_ID);
    steam
        .refuses(
            &with(genuine(), "openid.claimed_id", &victim),
            Rejection::MalformedClaimedId,
        )
        .await;
    steam
        .refuses(
            &with(genuine(), "openid.identity", &victim),
            Rejection::MalformedClaimedId,
        )
        .await;
}

#[tokio::test]
async fn an_assertion_from_another_provider_is_rejected() {
    let steam = Steam::gullible().await;
    let own_endpoint = format!("{}/openid/login", steam.server.uri());
    for endpoint in [
        "https://evil.example/openid/login",
        "http://steamcommunity.com/openid/login",
        "https://steamcommunity.com/openid/login/",
        "https://steamcommunity.com/openid/login?x=1",
        "https://steamcommunity.com/openid/",
        "https://STEAMCOMMUNITY.COM/openid/login",
        // Even the address the verifier itself posts to in this test: the
        // only acceptable value is the constant.
        own_endpoint.as_str(),
        "",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.op_endpoint", endpoint),
                Rejection::WrongEndpoint,
            )
            .await;
    }
}

#[tokio::test]
async fn a_signature_that_does_not_cover_every_field_is_rejected() {
    let steam = Steam::gullible().await;
    for signed in [
        // Leaves out the one field the attacker wants to change.
        "signed,op_endpoint,identity,return_to,response_nonce,assoc_handle",
        "signed,op_endpoint,claimed_id,identity,response_nonce,assoc_handle",
        "signed,op_endpoint,claimed_id,identity,return_to,assoc_handle",
        "op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle",
        "signed",
        "",
        // Same fields, but not the list Steam produces.
        "signed,op_endpoint,claimed_id,identity,return_to,response_nonce,assoc_handle,extra",
        "signed,op_endpoint,identity,claimed_id,return_to,response_nonce,assoc_handle",
        "signed, op_endpoint, claimed_id, identity, return_to, response_nonce, assoc_handle",
        "SIGNED,OP_ENDPOINT,CLAIMED_ID,IDENTITY,RETURN_TO,RESPONSE_NONCE,ASSOC_HANDLE",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.signed", signed),
                Rejection::UnexpectedSignedFields,
            )
            .await;
    }
}

#[tokio::test]
async fn every_field_is_required() {
    let steam = Steam::gullible().await;
    for field in [
        "ns",
        "mode",
        "op_endpoint",
        "claimed_id",
        "identity",
        "signed",
        "return_to",
        "response_nonce",
        "assoc_handle",
        "sig",
    ] {
        let params = without(genuine(), &format!("openid.{field}"));
        steam.refuses(&params, Rejection::MissingField(field)).await;
    }
    steam.refuses(&[], Rejection::MissingField("mode")).await;
}

#[tokio::test]
async fn repeated_parameters_are_rejected() {
    // If a parameter appears twice, Steam might check one copy while the
    // server reads the other.
    let steam = Steam::gullible().await;
    let mut params = genuine();
    params.push(("openid.claimed_id".to_owned(), claimed_id(VICTIM_ID)));
    steam
        .refuses(&params, Rejection::DuplicateField("claimed_id"))
        .await;

    let mut params = genuine();
    params.insert(
        0,
        (
            "openid.return_to".to_owned(),
            "https://evil.example/".to_owned(),
        ),
    );
    steam
        .refuses(&params, Rejection::DuplicateField("return_to"))
        .await;
}

#[tokio::test]
async fn only_a_positive_assertion_is_considered() {
    let steam = Steam::gullible().await;
    for mode in [
        "cancel",
        "setup_needed",
        "error",
        "check_authentication",
        "ID_RES",
        "",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.mode", mode),
                Rejection::NotAnAssertion,
            )
            .await;
    }
    steam
        .refuses(
            &with(genuine(), "openid.ns", "http://openid.net/signon/1.1"),
            Rejection::NotAnAssertion,
        )
        .await;
}

#[tokio::test]
async fn an_assertion_for_another_return_url_is_rejected() {
    let steam = Steam::gullible().await;
    for other in [
        // A sign-in the attacker completed on their own site, or with
        // their own `state`, replayed against ours.
        "https://evil.example/auth/steam/callback?state=k3J9xQ",
        "https://advisor.example/auth/steam/callback?state=attacker",
        "https://advisor.example/auth/steam/callback",
        "https://advisor.example/auth/steam/callback?state=k3J9xQ&x=1",
        "https://advisor.example/auth/steam/callback?state=k3J9xQ#x",
        "http://advisor.example/auth/steam/callback?state=k3J9xQ",
        "https://advisor.example.evil.example/auth/steam/callback?state=k3J9xQ",
        "https://ADVISOR.example/auth/steam/callback?state=k3J9xQ",
        "",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.return_to", other),
                Rejection::ReturnToMismatch,
            )
            .await;
    }
}

#[tokio::test]
async fn stale_and_future_nonces_are_rejected() {
    let steam = Steam::gullible().await;
    let max_age = i64::try_from(NONCE_MAX_AGE.as_secs()).expect("fits");
    let max_skew = i64::try_from(NONCE_MAX_CLOCK_SKEW.as_secs()).expect("fits");

    // Right at the edge of the window, in both directions: accepted. The
    // window reaches further back (a slow sign-in) than forward (only our
    // clock running behind Steam's).
    steam.clock.set(now() + max_age);
    steam
        .verify(&genuine())
        .await
        .expect("old but in the window");
    steam.clock.set(now() - max_skew);
    steam
        .verify(&genuine())
        .await
        .expect("clock skew in the window");

    let steam = Steam::gullible().await;
    for skew in [max_age + 1, -(max_skew + 1), -max_age, 86_400, -86_400] {
        steam.clock.set(now() + skew);
        steam.refuses(&genuine(), Rejection::StaleNonce).await;
    }

    // What the caller relies on: a nonce cannot pass the check for longer
    // than it is told to remember it.
    assert_eq!(
        NONCE_RETENTION.as_secs(),
        NONCE_MAX_AGE.as_secs() + NONCE_MAX_CLOCK_SKEW.as_secs()
    );
}

#[tokio::test]
async fn malformed_nonces_are_rejected() {
    let steam = Steam::gullible().await;
    for nonce in [
        "",
        "Yx8kPz1aQ==",
        "2026-11-29T12:00:00",
        "2026-11-29 12:00:00ZYx8k",
        "2026-11-29T12:00:00+01:00Yx8k",
        "2026-02-30T12:00:00ZYx8k",
        "1795953600",
        "9999999999-11-29T12:00:00Z",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.response_nonce", nonce),
                Rejection::MalformedNonce,
            )
            .await;
    }
}

#[tokio::test]
async fn an_assertion_steam_does_not_confirm_is_rejected() {
    for body in [
        format!("ns:{NS}\nis_valid:false\n"),
        format!("ns:{NS}\n"),
        "is_valid:true\n".to_owned(),
        format!("ns:{NS}\nis_valid:false\nis_valid:true\n"),
        format!("ns:{NS}\nis_valid:TRUE\n"),
        "<html><body>is_valid:true</body></html>".to_owned(),
        String::new(),
    ] {
        let steam =
            Steam::answering(ResponseTemplate::new(200).set_body_string(body.clone())).await;
        match steam.verify(&genuine()).await {
            Err(OpenIdError::Rejected(Rejection::NotConfirmed)) => {}
            other => panic!("expected NotConfirmed for {body:?}, got {other:?}"),
        }
        assert_eq!(steam.calls().await, 1);
    }
}

#[tokio::test]
async fn a_replayed_nonce_is_visible_to_the_caller() {
    // The verifier is stateless; single use is the caller's job, and the
    // returned nonce is what makes it possible.
    let steam = Steam::gullible().await;
    let mut seen = HashSet::new();

    let first = steam.verify(&genuine()).await.expect("accepted");
    assert!(seen.insert(first.nonce), "first use of the nonce");

    let replay = steam
        .verify(&genuine())
        .await
        .expect("still confirmed by Steam");
    assert!(
        !seen.insert(replay.nonce),
        "the replay carries the same nonce"
    );

    // A different sign-in has a different nonce.
    let other = with(
        genuine(),
        "openid.response_nonce",
        &format!("{NOW}AnotherOne"),
    );
    assert!(seen.insert(steam.verify(&other).await.expect("accepted").nonce));
}

#[tokio::test]
async fn steam_being_unavailable_is_retryable_not_a_rejection() {
    for (status, throttled) in [
        (429, true),
        (403, true),
        (500, false),
        (503, false),
        (302, false),
    ] {
        let steam = Steam::answering(
            ResponseTemplate::new(status).set_body_string(format!("ns:{NS}\nis_valid:true\n")),
        )
        .await;
        let err = steam.verify(&genuine()).await.expect_err("not verified");
        let OpenIdError::Unavailable(cause) = &err else {
            panic!("expected Unavailable for HTTP {status}, got {err:?}");
        };
        assert_eq!(
            matches!(cause, Error::RateLimited { .. }),
            throttled,
            "{status}: {cause:?}"
        );
        // A second check of the same nonce may be refused by Steam, so the
        // confirmation request is never repeated.
        assert_eq!(steam.calls().await, 1, "HTTP {status} was retried");

        let as_core: Error = err.into();
        assert!(as_core.is_transient(), "{status}: {as_core:?}");
    }
}

#[tokio::test]
async fn an_unreachable_steam_is_unavailable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = format!(
        "http://{}/openid/login",
        listener.local_addr().expect("addr")
    );
    drop(listener);
    let clock = Arc::new(FixedClock::new(now()));
    let verifier =
        OpenIdVerifier::with_endpoint_for_tests(Url::parse(&endpoint).expect("url"), clock)
            .expect("verifier");

    let err = verifier
        .verify(&genuine(), &return_to())
        .await
        .expect_err("unreachable");
    assert!(
        matches!(err, OpenIdError::Unavailable(Error::Upstream { .. })),
        "{err:?}"
    );
    // Callback parameters are a bearer credential for a few minutes; they
    // must not be echoed into errors.
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains("W0u5DRbtHE1GG0ZKXjerUZDUGmc"), "{shown}");
}

#[tokio::test]
async fn rejections_become_invalid_input_for_the_tool_layer() {
    let steam = Steam::gullible().await;
    let err = steam
        .verify(&with(genuine(), "openid.mode", "cancel"))
        .await
        .expect_err("rejected");
    let as_core: Error = err.into();
    assert!(matches!(as_core, Error::InvalidInput(_)), "{as_core:?}");
    assert!(!as_core.is_transient());
}

#[tokio::test]
async fn the_redirect_and_the_verification_agree_on_return_to() {
    // Whatever `authorization_url` sends as return_to is, byte for byte,
    // what `verify` expects Steam to echo.
    let steam = Steam::gullible().await;
    let realm = Url::parse("https://advisor.example").expect("url");
    let redirect = authorization_url(&realm, &return_to());
    let sent_return_to = redirect
        .query_pairs()
        .find(|(key, _)| key == "openid.return_to")
        .expect("return_to")
        .1
        .into_owned();
    let params = with(genuine(), "openid.return_to", &sent_return_to);
    steam.verify(&params).await.expect("accepted");
}

/// `verify` checks ten parameters. Anything else that a provider's request
/// parser might read as one of them (PHP folds `.`, space and `[` to `_`
/// and cuts names at NUL; other parsers ignore case or take the last of
/// two) is refused outright: never ignored, and never sent on to Steam
/// next to the values that were checked.
#[tokio::test]
async fn anything_else_in_the_openid_namespace_is_refused_and_never_forwarded() {
    let steam = Steam::gullible().await;
    for (key, value) in [
        ("openid.claimed.id", claimed_id(VICTIM_ID)),
        ("openid.claimed id", claimed_id(VICTIM_ID)),
        ("openid.claimed[id", claimed_id(VICTIM_ID)),
        ("openid_claimed_id", claimed_id(VICTIM_ID)),
        ("openid.identity\0", claimed_id(VICTIM_ID)),
        ("openid.identity[]", claimed_id(VICTIM_ID)),
        ("openid.Mode", "id_res".to_owned()),
        ("OpenID.mode", "id_res".to_owned()),
        ("OPENID.SIG", "attacker-signature".to_owned()),
        ("openid.sig ", "attacker-signature".to_owned()),
        (" openid.sig", "attacker-signature".to_owned()),
        ("\topenid.sig", "attacker-signature".to_owned()),
        ("\0openid.sig", "attacker-signature".to_owned()),
        (
            "openid.ns.sreg",
            "http://openid.net/extensions/sreg/1.1".to_owned(),
        ),
        ("openid.invalidate_handle", "x".to_owned()),
        ("openid.", "empty-name".to_owned()),
        ("openid", "bare".to_owned()),
    ] {
        let mut params = genuine();
        params.push((key.to_owned(), value.clone()));
        steam.refuses(&params, Rejection::UnexpectedField).await;

        // Wherever it stands in the query string.
        let mut params = vec![(key.to_owned(), value)];
        params.extend(genuine());
        steam.refuses(&params, Rejection::UnexpectedField).await;
    }

    // Parameters that are plainly not OpenID's stay the caller's business.
    let mut params = genuine();
    params.push(("utm_source".to_owned(), "openid.claimed_id".to_owned()));
    params.push(("open".to_owned(), "id".to_owned()));
    let login = steam.verify(&params).await.expect("accepted");
    assert_eq!(login.steam_id.to_string(), STEAM_ID);
    let requests = steam.server.received_requests().await.expect("recorded");
    let sent: Vec<String> = url::form_urlencoded::parse(&requests[0].body)
        .map(|(key, _)| key.into_owned())
        .collect();
    assert_eq!(
        sent,
        [
            "openid.ns",
            "openid.mode",
            "openid.op_endpoint",
            "openid.claimed_id",
            "openid.identity",
            "openid.return_to",
            "openid.response_nonce",
            "openid.assoc_handle",
            "openid.signed",
            "openid.sig",
        ]
    );
}

/// The two values that are not compared with anything, only passed on,
/// must at least look like what Steam issues.
#[tokio::test]
async fn handles_and_signatures_that_steam_would_not_issue_are_refused() {
    let steam = Steam::gullible().await;
    let long = "A".repeat(4_096);
    for handle in [
        "",
        "12 34",
        "1234\n5678",
        "1234\0",
        "h\u{e4}ndle",
        long.as_str(),
    ] {
        match steam
            .verify(&with(genuine(), "openid.assoc_handle", handle))
            .await
        {
            Err(OpenIdError::Rejected(
                Rejection::MalformedField("assoc_handle")
                | Rejection::MissingField("openid.assoc_handle"),
            )) => {}
            other => panic!("{handle:?} -> {other:?}"),
        }
    }
    for signature in [
        "not base64!",
        "W0u5DRbt HE1GG0ZKXjerUZDUGmc=",
        "W0u5DRbtHE1GG0ZKXjerUZDUGmc=\n",
        "W0u5DRbtHE1GG0ZKXjerUZDUGmc=&x=1",
        long.as_str(),
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.sig", signature),
                Rejection::MalformedField("sig"),
            )
            .await;
    }
    assert_eq!(steam.calls().await, 0);
}

/// Spellings of the victim's id that a lax parser would map onto it.
#[tokio::test]
async fn claimed_ids_that_only_resemble_an_account_url_are_rejected() {
    let steam = Steam::gullible().await;
    for trick in [
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}%00"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}\0"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}\r"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}\n{STEAM_ID}"),
        format!("https://steamcommunity.com/openid/id/%37{}", &VICTIM_ID[1..]),
        format!("https://steamcommunity.com/openid/id/0{VICTIM_ID}"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}.0"),
        // The same digits, full width.
        "https://steamcommunity.com/openid/id/\u{ff17}\u{ff16}\u{ff15}\u{ff16}\u{ff11}\u{ff11}\u{ff19}\u{ff17}\u{ff19}\u{ff16}\u{ff10}\u{ff12}\u{ff18}\u{ff17}\u{ff19}\u{ff13}\u{ff11}".to_owned(),
        format!("https://steamcommunity.com:443/openid/id/{VICTIM_ID}"),
        format!("HTTPS://steamcommunity.com/openid/id/{VICTIM_ID}"),
        format!("https://steamcommunity.com./openid/id/{VICTIM_ID}"),
        format!("https://steamcommunity.com/openid/id/{STEAM_ID}/../{VICTIM_ID}"),
        format!("https://steamcommunity.com/openid//id/{VICTIM_ID}"),
        format!("https://steamcommunity.com/openid/id/{VICTIM_ID}/?"),
        format!("https://steamcommunity.com/openid/id/{}", u64::MAX),
        // Just outside the range of individual accounts, on both sides.
        "https://steamcommunity.com/openid/id/76561202255233024".to_owned(),
        "https://steamcommunity.com/openid/id/76561197960265727".to_owned(),
        format!("https://steamcommunity.com\\@evil.example/openid/id/{VICTIM_ID}"),
    ] {
        let params = with(
            with(genuine(), "openid.claimed_id", &trick),
            "openid.identity",
            &trick,
        );
        steam.refuses(&params, Rejection::MalformedClaimedId).await;
    }
}

#[tokio::test]
async fn return_urls_and_endpoints_that_only_resemble_ours_are_rejected() {
    let steam = Steam::gullible().await;
    for other in [
        "https://advisor.example/auth/steam/callback?state=k3J9xQ&",
        "https://advisor.example/auth/steam/callback?state=k3J9xq",
        "https://advisor.example:443/auth/steam/callback?state=k3J9xQ ",
        "https://advisor.example/auth/steam/callback/?state=k3J9xQ",
        "https://advisor.example/auth/steam/callback?state=other",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.return_to", other),
                Rejection::ReturnToMismatch,
            )
            .await;
    }
    for endpoint in [
        "https://steamcommunity.com/openid/login/",
        "https://steamcommunity.com/openid/login?x",
        "http://steamcommunity.com/openid/login",
        "https://evil.example/openid/login",
    ] {
        steam
            .refuses(
                &with(genuine(), "openid.op_endpoint", endpoint),
                Rejection::WrongEndpoint,
            )
            .await;
    }
}

/// Answers from the confirmation endpoint that contain a yes without
/// being one.
#[tokio::test]
async fn only_a_clean_yes_from_steam_confirms_an_assertion() {
    for body in [
        format!("ns:{NS}\nis_valid:true\nis_valid:false\n"),
        format!("ns:{NS}\nerror:x is_valid:true\n"),
        format!("ns:{NS}\ris_valid:true\r"),
        format!("ns:{NS}\n is_valid:true\n"),
        format!("ns:{NS}\nis_valid:true\0\n"),
        format!("<html>ns:{NS}\nis_valid:true</html>"),
    ] {
        let steam =
            Steam::answering(ResponseTemplate::new(200).set_body_string(body.clone())).await;
        match steam.verify(&genuine()).await {
            Err(OpenIdError::Rejected(Rejection::NotConfirmed)) => {}
            other => panic!("expected NotConfirmed for {body:?}, got {other:?}"),
        }
    }
}

/// A nonce stamped five minutes ahead used to be accepted, and then stayed
/// acceptable for ten minutes: longer than a caller remembering nonces for
/// `NONCE_MAX_AGE` would have kept it.
#[tokio::test]
async fn a_nonce_from_minutes_ahead_is_refused() {
    let steam = Steam::gullible().await;
    for nonce in ["2026-11-29T12:05:00Zfuture", "2026-11-29T12:01:01Zfuture"] {
        steam
            .refuses(
                &with(genuine(), "openid.response_nonce", nonce),
                Rejection::StaleNonce,
            )
            .await;
    }
    // A minute of clock skew is allowed, and such a nonce stops passing
    // the check before `NONCE_RETENTION` has gone by.
    let skewed = with(
        genuine(),
        "openid.response_nonce",
        "2026-11-29T12:01:00Zskewed",
    );
    steam.verify(&skewed).await.expect("within the skew");
    let retention = i64::try_from(NONCE_RETENTION.as_secs()).expect("fits");
    steam.clock.set(now() + retention);
    steam.verify(&skewed).await.expect("last acceptable second");
    steam.clock.set(now() + retention + 1);
    assert!(matches!(
        steam.verify(&skewed).await,
        Err(OpenIdError::Rejected(Rejection::StaleNonce))
    ));
}

/// Steam confirming only the one genuine callback of these tests.
struct ConfirmsOnlyTheGenuineNonce;

impl wiremock::Respond for ConfirmsOnlyTheGenuineNonce {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let genuine = url::form_urlencoded::parse(&request.body)
            .any(|(key, value)| key == "openid.response_nonce" && value.ends_with("Yx8kPz1aQ=="));
        ResponseTemplate::new(200).set_body_string(format!("ns:{NS}\nis_valid:{genuine}\n"))
    }
}

async fn steam_with_budget(limit: RateLimit) -> Steam {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/openid/login"))
        .respond_with(ConfirmsOnlyTheGenuineNonce)
        .mount(&server)
        .await;
    let clock = Arc::new(FixedClock::new(now()));
    let endpoint = Url::parse(&format!("{}/openid/login", server.uri())).expect("url");
    let verifier =
        OpenIdVerifier::with_endpoint_and_limit_for_tests(endpoint, clock.clone(), limit)
            .expect("verifier");
    Steam {
        server,
        verifier,
        clock,
    }
}

/// Sixteen well-formed forgeries at once cost the forger nothing. With the
/// default budget they must not make the next genuine sign-in fail.
#[tokio::test]
async fn a_burst_of_forged_callbacks_does_not_lock_a_genuine_sign_in_out() {
    let steam = Arc::new(steam_with_budget(RateLimit::STEAM_COMMUNITY).await);
    let forgeries: Vec<_> = (0..16)
        .map(|n| {
            let steam = steam.clone();
            tokio::spawn(async move {
                let forged = with(
                    genuine(),
                    "openid.response_nonce",
                    &format!("{NOW}forged{n}"),
                );
                steam.verify(&forged).await
            })
        })
        .collect();
    for forgery in forgeries {
        let outcome = forgery.await.expect("joined");
        assert!(
            matches!(outcome, Err(OpenIdError::Rejected(Rejection::NotConfirmed))),
            "{outcome:?}"
        );
    }

    let login = steam.verify(&genuine()).await.expect("accepted");
    assert_eq!(login.steam_id.to_string(), STEAM_ID);
}

/// What can be refused without asking Steam never touches the budget,
/// however much of it arrives.
#[tokio::test]
async fn callbacks_refused_locally_spend_nothing_of_the_budget() {
    let one_request = RateLimit {
        burst: 1,
        per_second: 0.1,
        max_concurrent: 1,
        max_wait: Duration::from_millis(20),
    };
    let steam = steam_with_budget(one_request).await;
    for n in 0..200 {
        let forged = match n % 4 {
            0 => with(genuine(), "openid.claimed_id", &claimed_id(VICTIM_ID)),
            1 => with(genuine(), "openid.return_to", "https://evil.example/"),
            2 => with(
                genuine(),
                "openid.response_nonce",
                "2020-01-01T00:00:00Zold",
            ),
            _ => without(genuine(), "openid.sig"),
        };
        assert!(matches!(
            steam.verify(&forged).await,
            Err(OpenIdError::Rejected(_))
        ));
    }
    assert_eq!(steam.calls().await, 0);
    steam
        .verify(&genuine())
        .await
        .expect("the one request is still there");
}

/// When the budget does run out, the caller can tell: it is not a
/// rejection, it is not Steam's doing, and it comes with a time to retry.
#[tokio::test]
async fn an_exhausted_budget_is_reported_as_such() {
    let one_request = RateLimit {
        burst: 1,
        per_second: 0.1,
        max_concurrent: 1,
        max_wait: Duration::from_millis(20),
    };
    let steam = steam_with_budget(one_request).await;
    steam.verify(&genuine()).await.expect("accepted");

    let err = steam.verify(&genuine()).await.expect_err("no budget");
    assert!(matches!(err, OpenIdError::Unavailable(_)), "{err:?}");
    assert!(err.is_throttled());
    assert!(err.throttled_by_own_budget());
    let wait = err.retry_after().expect("a time to retry");
    assert!(
        wait > Duration::from_secs(1) && wait <= Duration::from_secs(10),
        "{wait:?}"
    );
    assert_eq!(steam.calls().await, 1, "Steam was not asked again");
    let as_core: Error = err.into();
    assert!(as_core.is_transient());

    // Steam saying "too many requests" is throttling too, but not ours.
    let throttled =
        Steam::answering(ResponseTemplate::new(429).insert_header("retry-after", "30")).await;
    let err = throttled.verify(&genuine()).await.expect_err("429");
    assert!(err.is_throttled());
    assert!(!err.throttled_by_own_budget());
    assert_eq!(err.retry_after(), Some(Duration::from_secs(30)));

    // And a rejection is neither.
    let gullible = Steam::gullible().await;
    let err = gullible
        .verify(&without(genuine(), "openid.sig"))
        .await
        .expect_err("rejected");
    assert!(!err.is_throttled() && !err.throttled_by_own_budget());
    assert_eq!(err.retry_after(), None);
}
