//! `/token`, `/revoke`, and which tokens `/mcp` accepts.

use reqwest::{Response, StatusCode};
use serde_json::json;
use steam_mcp_core::SteamId;
use steam_mcp_core::ports::Clock;
use steam_mcp_core::testing::{other_user, test_user};
use steam_mcp_storage::{NewToken, SecretHash, TokenIssue, TokenKind};

use crate::support::{
    AuthRequest, Browser, Harness, Setup, Tokens, WEB_REDIRECT, challenge, header_text, json_body,
    oauth_error, page, third_user,
};

const DAY: i64 = 24 * 60 * 60;

fn bad_request(error: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, error.to_owned())
}

/// A code redemption with one parameter replaced, or left out.
async fn redeem_with(
    harness: &Harness,
    request: &AuthRequest,
    code: &str,
    name: &str,
    value: Option<&str>,
) -> Response {
    let resource = harness.resource();
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", request.verifier.as_str()),
        ("client_id", request.client_id.as_str()),
        ("redirect_uri", request.redirect_uri.as_str()),
        ("resource", resource.as_str()),
    ];
    form.retain(|(key, _)| *key != name);
    if let Some(value) = value {
        form.push((name, value));
    }
    harness.post_form("/token", &form).await
}

/// That a refused bearer token is refused as RFC 6750 says.
async fn assert_refused(harness: &Harness, token: &str, why: &str) {
    let response = harness.mcp(Some(token), "tools/list", json!({})).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{why}");
    assert!(
        challenge(&response).ends_with("error=\"invalid_token\""),
        "{why}"
    );
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
}

/// A secret with the shape of an access (`smcp_at_`) or refresh
/// (`smcp_rt_`) token that reads as `label` in a failure message. What
/// does not have the shape is refused without being looked up.
fn shaped(prefix: &str, label: &str) -> String {
    let body: String = label
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .chain(std::iter::repeat('A'))
        .take(43)
        .collect();
    format!("{prefix}{body}")
}

/// Puts a token straight into the store, as if it had been issued with
/// these properties.
async fn plant(harness: &Harness, secret: &str, change: impl FnOnce(&mut NewToken)) {
    static FAMILY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let family = FAMILY.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut token = NewToken {
        hash: SecretHash::of(secret),
        kind: TokenKind::Access,
        family_id: format!("planted-family-{family}"),
        client_id: String::new(),
        steam_id: test_user(),
        scope: "steam".to_owned(),
        resource: Some(harness.resource()),
        expires_at: harness.clock().now() + 3_600,
    };
    change(&mut token);
    let issue = harness
        .backend
        .auth_store
        .insert_tokens(vec![token])
        .await
        .expect("store");
    assert_eq!(issue, TokenIssue::Stored);
}

#[tokio::test]
async fn a_code_is_bound_to_the_request_it_answers() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let other_client = harness.register("Other", &[WEB_REDIRECT]).await;
    let wrong_verifier = "w".repeat(43);

    // Requests that are wrong before the code is looked at leave it alone.
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    let malformed = [
        ("code_verifier", None, bad_request("invalid_request")),
        (
            "code_verifier",
            Some("too-short"),
            bad_request("invalid_request"),
        ),
        (
            "code_verifier",
            Some("has spaces and is long enough to be a verifier!"),
            bad_request("invalid_request"),
        ),
        ("client_id", None, bad_request("invalid_client")),
        (
            "client_id",
            Some("nobody-registered-this"),
            bad_request("invalid_client"),
        ),
        (
            "resource",
            Some("https://other.example/mcp"),
            bad_request("invalid_target"),
        ),
        (
            "resource",
            Some(harness.issuer.as_str()),
            bad_request("invalid_target"),
        ),
        ("grant_type", None, bad_request("invalid_request")),
        (
            "grant_type",
            Some("client_credentials"),
            bad_request("unsupported_grant_type"),
        ),
        (
            "grant_type",
            Some("password"),
            bad_request("unsupported_grant_type"),
        ),
        (
            "grant_type",
            Some("urn:ietf:params:oauth:grant-type:device_code"),
            bad_request("unsupported_grant_type"),
        ),
        (
            "client_secret",
            Some("hunter2"),
            bad_request("invalid_client"),
        ),
    ];
    for (name, value, expected) in malformed {
        let response = redeem_with(&harness, &request, &code, name, value).await;
        assert_eq!(oauth_error(response).await, expected, "{name}={value:?}");
    }
    // A parameter sent twice is ambiguous, whichever it is.
    let twice = format!(
        "grant_type=authorization_code&code={code}&code=other&code_verifier={}&client_id={}",
        request.verifier, request.client_id
    );
    let response = harness
        .http
        .post(harness.url("/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(twice)
        .send()
        .await
        .expect("answer");
    assert_eq!(oauth_error(response).await, bad_request("invalid_request"));
    // Clients here are public. One that sends credentials believes
    // something else and is told so.
    let response = harness
        .http
        .post(harness.url("/token"))
        .basic_auth(&request.client_id, Some("hunter2"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("grant_type=authorization_code&code={code}"))
        .send()
        .await
        .expect("answer");
    assert!(challenge(&response).starts_with("Basic "));
    assert_eq!(
        oauth_error(response).await,
        (StatusCode::UNAUTHORIZED, "invalid_client".to_owned())
    );
    // Not a form.
    let response = harness
        .post_json(
            "/token",
            &json!({ "grant_type": "authorization_code", "code": code }),
        )
        .await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_request"));
    // After all that, the code still works.
    assert_eq!(
        harness.redeem(&request, &code).await.status(),
        StatusCode::OK
    );

    // Requests that present the code with the wrong proof use it up: each
    // is refused, and so is the correct request that follows.
    let wrong_proofs = [
        ("code_verifier", Some(wrong_verifier.as_str())),
        (
            "redirect_uri",
            Some("https://claude.ai/api/mcp/auth_callback/"),
        ),
        ("redirect_uri", Some("https://evil.example/callback")),
        ("client_id", Some(other_client.as_str())),
    ];
    for (name, value) in wrong_proofs {
        let code = harness.grant(&Browser::new(), &request, test_user()).await;
        let response = redeem_with(&harness, &request, &code, name, value).await;
        assert_eq!(
            oauth_error(response).await,
            bad_request("invalid_grant"),
            "{name}={value:?}"
        );
        let response = harness.redeem(&request, &code).await;
        assert_eq!(
            oauth_error(response).await,
            bad_request("invalid_grant"),
            "no second try after {name}={value:?}"
        );
    }

    // Codes that never were.
    let long = "c".repeat(257);
    for code in [
        "",
        "smcp_ac_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        &long,
    ] {
        let response = harness.redeem(&request, code).await;
        let (status, error) = oauth_error(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            error == "invalid_grant" || error == "invalid_request",
            "{error}"
        );
    }

    // The least a client has to send (OAuth 2.1 dropped the redirect URI
    // here, and the resource is optional).
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    let response = harness
        .post_form(
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", &request.verifier),
                ("client_id", &request.client_id),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let tokens = Tokens::parse(&json_body(response).await);
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
}

#[tokio::test]
async fn a_code_works_once_and_a_second_use_ends_what_the_first_obtained() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    let response = harness.redeem(&request, &code).await;
    assert_eq!(response.status(), StatusCode::OK);
    let tokens = Tokens::parse(&json_body(response).await);
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);

    // Somebody else's grant, to see that it is left alone.
    let (other_request, other_tokens) = harness.sign_in(other_user()).await;

    // The code again: by a thief who captured it, or by the client itself.
    // Either way two parties may hold it now.
    let response = harness.redeem(&request, &code).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));

    assert_refused(&harness, &tokens.access, "the first access token").await;
    let response = harness.refresh(&request.client_id, &tokens.refresh).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    // And a third time changes nothing.
    let response = harness.redeem(&request, &code).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));

    assert_eq!(
        harness.status_with(&other_tokens.access).await,
        StatusCode::OK
    );
    let response = harness
        .refresh(&other_request.client_id, &other_tokens.refresh)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn refresh_tokens_rotate_and_a_reused_one_ends_the_grant() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let (request, first) = harness.sign_in(test_user()).await;
    let other_client = harness.register("Other", &[WEB_REDIRECT]).await;

    // Things that are not this client's refresh token change nothing.
    let not_refresh_tokens = [
        (request.client_id.as_str(), first.access.as_str()),
        (
            request.client_id.as_str(),
            "smcp_rt_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        ),
        (other_client.as_str(), first.refresh.as_str()),
    ];
    for (client_id, token) in not_refresh_tokens {
        let response = harness.refresh(client_id, token).await;
        assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    }
    let response = harness
        .refresh("nobody-registered-this", &first.refresh)
        .await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_client"));
    // Nor do requests that are refused for what they ask.
    for (name, value, error) in [
        ("scope", "admin", "invalid_scope"),
        ("resource", "https://other.example/mcp", "invalid_target"),
    ] {
        let response = harness
            .post_form(
                "/token",
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &first.refresh),
                    ("client_id", &request.client_id),
                    (name, value),
                ],
            )
            .await;
        assert_eq!(oauth_error(response).await, bad_request(error));
    }
    assert_eq!(harness.status_with(&first.access).await, StatusCode::OK);

    // A refresh: a new pair, for the same user and audience.
    let response = harness
        .post_form(
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &first.refresh),
                ("client_id", &request.client_id),
                ("resource", &harness.resource()),
                ("scope", "steam"),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    let body = json_body(response).await;
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["expires_in"], 3600);
    assert_eq!(body["scope"], "steam");
    let second = Tokens::parse(&body);
    assert_ne!(second.access, first.access);
    assert_ne!(second.refresh, first.refresh);
    assert_eq!(harness.status_with(&second.access).await, StatusCode::OK);
    let listing = harness
        .call_tool(&second.access, "list_memories", json!({}))
        .await;
    assert!(!listing.is_empty());

    // And again, with the new one.
    let response = harness.refresh(&request.client_id, &second.refresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    let third = Tokens::parse(&json_body(response).await);
    assert_eq!(harness.status_with(&third.access).await, StatusCode::OK);

    // The first refresh token shows up a second time. Whoever sends it,
    // two parties have held it, so everything descended from it ends.
    let response = harness.refresh(&request.client_id, &first.refresh).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    for (token, which) in [
        (&first.access, "the first access token"),
        (&second.access, "the second access token"),
        (&third.access, "the latest access token"),
    ] {
        assert_refused(&harness, token, which).await;
    }
    for refresh in [&second.refresh, &third.refresh] {
        let response = harness.refresh(&request.client_id, refresh).await;
        assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    }
}

#[tokio::test]
async fn a_refresh_cannot_add_scope() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let (request, tokens) = harness.sign_in(test_user()).await;
    let response = harness
        .post_form(
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &tokens.refresh),
                ("client_id", &request.client_id),
                ("scope", "steam offline_access"),
            ],
        )
        .await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_scope"));
    // The token was presented and is spent; the grant goes with it rather
    // than leaving successors nobody received.
    assert_refused(&harness, &tokens.access, "after asking for more").await;
    let response = harness.refresh(&request.client_id, &tokens.refresh).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));

    // A grant without the `steam` scope gets tokens that open nothing.
    let narrow = harness.web_client().await.with("scope", "offline_access");
    let narrow_tokens = harness.tokens_for(&narrow, test_user()).await;
    let response = harness
        .mcp(Some(&narrow_tokens.access), "tools/list", json!({}))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(challenge(&response).ends_with("error=\"insufficient_scope\""));
    // And a refresh does not widen it.
    let response = harness
        .refresh(&narrow.client_id, &narrow_tokens.refresh)
        .await;
    let body = json_body(response).await;
    assert_eq!(body["scope"], "offline_access");
    let refreshed = Tokens::parse(&body);
    let response = harness
        .mcp(Some(&refreshed.access), "tools/list", json!({}))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn codes_and_tokens_expire() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;

    // A code lasts a minute.
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    harness.clock().advance(61);
    let response = harness.redeem(&request, &code).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    harness.clock().advance(59);
    let response = harness.redeem(&request, &code).await;
    assert_eq!(response.status(), StatusCode::OK);
    let first = Tokens::parse(&json_body(response).await);

    // An access token an hour.
    harness.clock().advance(3_599);
    assert_eq!(harness.status_with(&first.access).await, StatusCode::OK);
    harness.clock().advance(2);
    assert_refused(&harness, &first.access, "an hour has passed").await;

    // The refresh token outlives it, by thirty days from its issue.
    harness.clock().advance(29 * DAY);
    let response = harness.refresh(&request.client_id, &first.refresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second = Tokens::parse(&json_body(response).await);
    assert_eq!(harness.status_with(&second.access).await, StatusCode::OK);

    harness.clock().advance(30 * DAY + 1);
    assert_refused(&harness, &second.access, "long expired").await;
    let response = harness.refresh(&request.client_id, &second.refresh).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));

    // Nothing for it but to sign in again, which works.
    let again = harness.tokens_for(&request, test_user()).await;
    assert_eq!(harness.status_with(&again.access).await, StatusCode::OK);
}

#[tokio::test]
async fn mcp_serves_only_current_access_tokens_issued_for_it() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let (request, tokens) = harness.sign_in(test_user()).await;
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    let steam_calls = harness.steam().api_calls();

    // The control: a planted token with nothing wrong is accepted, so the
    // refusals below are about what was changed.
    let good = shaped("smcp_at_", "good");
    plant(&harness, &good, |token| {
        token.client_id = request.client_id.clone()
    })
    .await;
    assert_eq!(harness.status_with(&good).await, StatusCode::OK);

    let other_resource = format!("{}/", harness.resource());
    let client = request.client_id.clone();
    type Change = Box<dyn FnOnce(&mut NewToken)>;
    let flawed: [(&str, Change); 8] = [
        (
            "planted-no-audience",
            Box::new(|token| token.resource = None),
        ),
        (
            "planted-other-audience",
            Box::new(|token| token.resource = Some("https://other.example/mcp".to_owned())),
        ),
        (
            "planted-issuer-audience",
            Box::new({
                let issuer = harness.issuer.clone();
                move |token| token.resource = Some(issuer)
            }),
        ),
        (
            "planted-similar-audience",
            Box::new(move |token| token.resource = Some(other_resource)),
        ),
        (
            "planted-unknown-client",
            Box::new(|token| token.client_id = "nobody-registered-this".to_owned()),
        ),
        (
            "planted-refresh",
            Box::new(|token| token.kind = TokenKind::Refresh),
        ),
        (
            "planted-expired",
            Box::new(|token| token.expires_at -= 3_600),
        ),
        (
            "planted-long-expired",
            Box::new(|token| token.expires_at -= 30 * DAY),
        ),
    ];
    for (label, change) in flawed {
        let client = client.clone();
        let secret = shaped("smcp_at_", label);
        plant(&harness, &secret, |token| {
            token.client_id = client;
            change(token);
        })
        .await;
        assert_refused(&harness, &secret, label).await;
    }

    // Things that are not access tokens.
    let long = "t".repeat(257);
    for (token, what) in [
        (tokens.refresh.as_str(), "a refresh token"),
        (code.as_str(), "an authorization code"),
        (
            "smcp_at_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "a guess",
        ),
        (request.client_id.as_str(), "a client id"),
        (long.as_str(), "something long"),
    ] {
        assert_refused(&harness, token, what).await;
    }
    // A token with the wrong case is another token.
    assert_refused(&harness, &tokens.access.to_ascii_uppercase(), "upper case").await;

    // A token anywhere but in the Authorization header is not looked at:
    // the request counts as carrying none.
    let attempts = [
        harness
            .mcp_request("tools/list", json!({}))
            .header("authorization", format!("Basic {}", tokens.access)),
        harness
            .mcp_request("tools/list", json!({}))
            .header("authorization", tokens.access.clone()),
        harness
            .mcp_request("tools/list", json!({}))
            .header("x-access-token", tokens.access.clone()),
        harness
            .mcp_request("tools/list", json!({}))
            .header("cookie", format!("access_token={}", tokens.access)),
    ];
    for attempt in attempts {
        let response = attempt.send().await.expect("answer");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = harness
        .http
        .post(harness.url(&format!("/mcp?access_token={}", tokens.access)))
        .header("accept", "application/json, text/event-stream")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        !challenge(&response).contains("error="),
        "no token was presented"
    );

    // None of the refusals made the server call Steam, and the real token
    // still works after all of them.
    assert_eq!(harness.steam().api_calls(), steam_calls);
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
}

#[tokio::test]
async fn tokens_of_a_client_that_is_gone_are_worth_nothing() {
    let harness = Harness::start(&["--oauth-public"]).await;
    // A refresh token whose client is no longer registered (clients are
    // evicted when the table is full).
    let orphan = shaped("smcp_rt_", "orphan");
    plant(&harness, &orphan, |token| {
        token.kind = TokenKind::Refresh;
        token.client_id = "evicted-client".to_owned();
    })
    .await;
    let response = harness.refresh("evicted-client", &orphan).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_client"));
    // Another client cannot adopt it either.
    let other = harness.register("Other", &[WEB_REDIRECT]).await;
    let response = harness.refresh(&other, &orphan).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
}

#[tokio::test]
async fn revoking_either_token_ends_the_grant() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let (request, by_access) = harness.sign_in(test_user()).await;
    let by_refresh = harness.tokens_for(&request, test_user()).await;
    let (_, bystander) = harness.sign_in(other_user()).await;

    let revoke = |form: Vec<(&'static str, String)>| {
        let harness = &harness;
        async move {
            let form: Vec<(&str, &str)> = form
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            harness.post_form("/revoke", &form).await
        }
    };

    // Whatever is sent, the answer does not say whether it was a token.
    for token in [
        "unknown".to_owned(),
        "t".repeat(300),
        by_access.access.clone(),
        by_access.access.clone(),
        by_refresh.refresh.clone(),
    ] {
        let response = revoke(vec![
            ("token", token),
            ("token_type_hint", "access_token".to_owned()),
        ])
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
        assert_eq!(json_body(response).await, json!({}));
    }
    for tokens in [&by_access, &by_refresh] {
        assert_refused(&harness, &tokens.access, "revoked").await;
        let response = harness.refresh(&request.client_id, &tokens.refresh).await;
        assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    }
    assert_eq!(harness.status_with(&bystander.access).await, StatusCode::OK);

    // The request has to be a revocation request.
    let response = revoke(vec![]).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_request"));
    let response = revoke(vec![
        ("token", bystander.access.clone()),
        ("client_secret", "hunter2".to_owned()),
    ])
    .await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_client"));
    assert_eq!(harness.status_with(&bystander.access).await, StatusCode::OK);
}

/// A private server for `allowed`, reachable under a fixed public URL so
/// that it can be restarted with another list.
fn private_server(allowed: &[SteamId]) -> Setup {
    let mut setup = Setup {
        public_url: Some("https://steam.example.test".to_owned()),
        ..Setup::default()
    };
    for id in allowed {
        setup.args.push("--allowed-steam-id".to_owned());
        setup.args.push(id.to_string());
    }
    setup
}

#[tokio::test]
async fn leaving_the_allow_list_ends_an_accounts_sessions() {
    let (alice, bob) = (test_user(), other_user());
    let harness = Harness::start_with(private_server(&[alice, bob])).await;
    let (alice_request, alice_tokens) = harness.sign_in(alice).await;
    let (bob_request, bob_tokens) = harness.sign_in(bob).await;
    // A code Alice obtained but has not redeemed yet.
    let pending_request = harness.web_client().await;
    let pending_code = harness
        .grant(&Browser::new(), &pending_request, alice)
        .await;
    for tokens in [&alice_tokens, &bob_tokens] {
        assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
    }

    // The operator takes Alice off the list and restarts.
    let world = harness.stop().await;
    let mut setup = private_server(&[bob]);
    setup.world = Some(world);
    let harness = Harness::start_with(setup).await;

    assert_refused(&harness, &alice_tokens.access, "no longer allowed").await;
    let response = harness.redeem(&pending_request, &pending_code).await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    let response = harness
        .refresh(&alice_request.client_id, &alice_tokens.refresh)
        .await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    // She cannot sign in again either: Steam confirms who she is, and the
    // server tells her so without telling the client anything.
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &alice_request).await;
    let callback = harness.steam().sign_in(&return_to, alice);
    let (status, html) = page(browser.get(&harness.local(&callback)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains("<h1>This server is private</h1>"), "{html}");

    // Bob notices nothing.
    assert_eq!(
        harness.status_with(&bob_tokens.access).await,
        StatusCode::OK
    );
    let response = harness
        .refresh(&bob_request.client_id, &bob_tokens.refresh)
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    // Back on the list, Alice starts over: what was refused stays ended.
    let world = harness.stop().await;
    let mut setup = private_server(&[alice, bob, third_user()]);
    setup.world = Some(world);
    let harness = Harness::start_with(setup).await;
    let response = harness
        .refresh(&alice_request.client_id, &alice_tokens.refresh)
        .await;
    assert_eq!(oauth_error(response).await, bad_request("invalid_grant"));
    let fresh = harness.tokens_for(&alice_request, alice).await;
    assert_eq!(harness.status_with(&fresh.access).await, StatusCode::OK);
}
