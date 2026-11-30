//! What `/authorize` refuses, and how it says so.

use reqwest::StatusCode;
use serde_json::json;
use steam_mcp_core::testing::test_user;

use crate::support::{
    AuthRequest, Browser, Harness, WEB_REDIRECT, base_of, handoff, header_text, json_body,
    location, oauth_error, page, query_of,
};

/// The error a request is sent back to the client with.
async fn client_error(harness: &Harness, request: &AuthRequest) -> (String, Option<String>) {
    let browser = Browser::new();
    let response = harness.authorize(&browser, request).await;
    assert_eq!(response.status(), StatusCode::FOUND, "{:?}", request.params);
    assert!(
        browser.cookies().is_empty(),
        "no sign-in was started, so no cookie is set"
    );
    let target = location(&response);
    assert_eq!(base_of(&target), base_of(&request.redirect_uri));
    let answer = query_of(&target);
    assert_eq!(answer["iss"], harness.issuer);
    assert!(!answer.contains_key("code"));
    assert!(answer.contains_key("error_description"));
    (answer["error"].clone(), answer.get("state").cloned())
}

#[tokio::test]
async fn requests_that_cannot_be_trusted_are_answered_with_a_page_not_a_redirect() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let good = harness.web_client().await;
    let other_client = harness
        .register("Other", &["https://other.example/callback"])
        .await;

    let untrusted = [
        ("no client", good.clone().without("client_id")),
        (
            "unknown client",
            good.clone().with("client_id", "nobody-registered-this"),
        ),
        (
            "two clients",
            good.clone().with_another("client_id", &other_client),
        ),
        ("no redirect URI", good.clone().without("redirect_uri")),
        (
            "two redirect URIs",
            good.clone()
                .with_another("redirect_uri", "https://evil.example/callback"),
        ),
        (
            "another client's redirect URI",
            good.clone()
                .with("redirect_uri", "https://other.example/callback"),
        ),
        // Open-redirect attempts: none of these is the registered URI.
        (
            "another host",
            good.clone()
                .with("redirect_uri", "https://evil.example/api/mcp/auth_callback"),
        ),
        (
            "a look-alike host",
            good.clone().with(
                "redirect_uri",
                "https://claude.ai.evil.example/api/mcp/auth_callback",
            ),
        ),
        (
            "the host as a user name",
            good.clone().with(
                "redirect_uri",
                "https://claude.ai@evil.example/api/mcp/auth_callback",
            ),
        ),
        (
            "a longer path",
            good.clone()
                .with("redirect_uri", "https://claude.ai/api/mcp/auth_callback/x"),
        ),
        (
            "path traversal",
            good.clone().with(
                "redirect_uri",
                "https://claude.ai/api/mcp/auth_callback/../x",
            ),
        ),
        (
            "an added query",
            good.clone().with(
                "redirect_uri",
                "https://claude.ai/api/mcp/auth_callback?next=evil",
            ),
        ),
        (
            "a fragment",
            good.clone()
                .with("redirect_uri", "https://claude.ai/api/mcp/auth_callback#x"),
        ),
        (
            "plain http",
            good.clone()
                .with("redirect_uri", "http://claude.ai/api/mcp/auth_callback"),
        ),
        (
            "another port",
            good.clone().with(
                "redirect_uri",
                "https://claude.ai:8443/api/mcp/auth_callback",
            ),
        ),
        (
            "upper case",
            good.clone()
                .with("redirect_uri", "https://CLAUDE.AI/api/mcp/auth_callback"),
        ),
        (
            "a trailing slash",
            good.clone()
                .with("redirect_uri", "https://claude.ai/api/mcp/auth_callback/"),
        ),
        (
            "a script",
            good.clone().with("redirect_uri", "javascript:alert(1)"),
        ),
        (
            "a data URL",
            good.clone()
                .with("redirect_uri", "data:text/html,<script>alert(1)</script>"),
        ),
        (
            "a relative path",
            good.clone().with("redirect_uri", "/api/mcp/auth_callback"),
        ),
        (
            "a backslash",
            good.clone()
                .with("redirect_uri", "https://claude.ai\\@evil.example/"),
        ),
        (
            "a line break",
            good.clone().with(
                "redirect_uri",
                "https://claude.ai/api/mcp/auth_callback\r\nLocation: https://evil.example",
            ),
        ),
        (
            "an oversized client id",
            good.clone().with("client_id", &"c".repeat(1_025)),
        ),
    ];
    for (what, request) in untrusted {
        let browser = Browser::new();
        let response = harness.authorize(&browser, &request).await;
        assert!(
            header_text(&response, "set-cookie").is_none(),
            "{what}: no cookie"
        );
        // `page` asserts that there is no Location header.
        let (status, html) = page(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}");
        assert!(
            html.contains("This sign-in cannot continue"),
            "{what}: {html}"
        );
        assert!(
            !html.contains("evil.example"),
            "{what}: nothing is echoed: {html}"
        );
    }
    assert_eq!(harness.steam().confirmations(), 0);
}

#[tokio::test]
async fn other_mistakes_are_reported_to_the_client() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let good = harness.web_client().await;
    let resource = harness.resource();

    let cases = [
        // PKCE with S256 is mandatory.
        ("invalid_request", good.clone().without("code_challenge")),
        (
            "invalid_request",
            good.clone().without("code_challenge_method"),
        ),
        (
            "invalid_request",
            good.clone().with("code_challenge_method", "plain"),
        ),
        (
            "invalid_request",
            good.clone()
                .with("code_challenge", &good.verifier)
                .with("code_challenge_method", "plain"),
        ),
        (
            "invalid_request",
            good.clone().with("code_challenge", "too-short"),
        ),
        (
            "invalid_request",
            good.clone().with("code_challenge", &"a".repeat(44)),
        ),
        (
            "invalid_request",
            good.clone().with("code_challenge", &"=".repeat(43)),
        ),
        (
            "invalid_request",
            good.clone().with_another("code_challenge", &"a".repeat(43)),
        ),
        // Only the code flow.
        ("invalid_request", good.clone().without("response_type")),
        (
            "unsupported_response_type",
            good.clone().with("response_type", "token"),
        ),
        (
            "unsupported_response_type",
            good.clone().with("response_type", "code id_token"),
        ),
        (
            "invalid_request",
            good.clone().with_another("response_type", "code"),
        ),
        // The token has to be asked for this server's MCP endpoint (RFC 8707).
        ("invalid_target", good.clone().without("resource")),
        (
            "invalid_target",
            good.clone().with("resource", "https://other.example/mcp"),
        ),
        (
            "invalid_target",
            good.clone().with("resource", &harness.issuer),
        ),
        (
            "invalid_target",
            good.clone().with("resource", &format!("{resource}/extra")),
        ),
        (
            "invalid_target",
            good.clone().with("resource", &format!("{resource}?x=1")),
        ),
        (
            "invalid_target",
            good.clone().with_another("resource", &resource),
        ),
        // Scopes this server does not have.
        ("invalid_scope", good.clone().with("scope", "admin")),
        ("invalid_scope", good.clone().with("scope", "steam admin")),
        ("invalid_scope", good.clone().with_another("scope", "steam")),
    ];
    for (expected, request) in cases {
        let (error, state) = client_error(&harness, &request).await;
        assert_eq!(error, expected, "{:?}", request.params);
        assert_eq!(
            state.as_deref(),
            Some("state-1"),
            "state is echoed with errors"
        );
    }
    // A state that cannot be echoed is not.
    for request in [
        good.clone().with("state", &"s".repeat(1_025)),
        good.clone().with_another("state", "second"),
    ] {
        let (error, state) = client_error(&harness, &request).await;
        assert_eq!(error, "invalid_request");
        assert_eq!(state, None);
    }
    // And a request without one gets none back.
    let (error, state) =
        client_error(&harness, &good.clone().without("state").without("resource")).await;
    assert_eq!((error.as_str(), state), ("invalid_target", None));

    // What a careful client may vary: a trailing slash on the resource,
    // no scope at all, `offline_access` next to `steam`.
    for request in [
        good.clone().with("resource", &format!("{resource}/")),
        good.clone().without("scope"),
        good.clone().with("scope", "offline_access steam"),
        good.clone().with("state", &"s".repeat(1_024)),
    ] {
        let browser = Browser::new();
        harness.begin(&browser, &request).await;
        assert_eq!(browser.cookies().len(), 1);
    }
    assert_eq!(harness.steam().confirmations(), 0, "nobody signed in");
}

#[tokio::test]
async fn state_comes_back_exactly_as_it_was_sent() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let odd = "a b+c&d=e#f%20g%\"<>'\\/?;:@\u{e9}\u{4e2d}\u{1F3AE}\ttab";
    let request = harness.web_client().await.with("state", odd);

    // With a code.
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    let (_, html) = page(harness.decide(&browser, &consent, "allow").await).await;
    let target = handoff(&html);
    assert_eq!(query_of(&target)["state"], odd);
    assert!(target.is_ascii(), "the URL itself is plain ASCII: {target}");

    // With an error from the user.
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    let (_, html) = page(harness.decide(&browser, &consent, "deny").await).await;
    let answer = query_of(&handoff(&html));
    assert_eq!(answer["error"], "access_denied");
    assert_eq!(answer["state"], odd);
    assert!(!answer.contains_key("code"));

    // With an error from `/authorize`.
    let (error, state) = client_error(&harness, &request.clone().with("scope", "admin")).await;
    assert_eq!(error, "invalid_scope");
    assert_eq!(state.as_deref(), Some(odd));
}

#[tokio::test]
async fn hostile_text_is_neither_markup_nor_a_header() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let name =
        "<script>alert(1)</script>\"><img src=x onerror=alert(2)>\r\nSet-Cookie: pwned=1\u{202e}";
    let response = harness
        .post_json(
            "/register",
            &json!({ "client_name": name, "redirect_uris": [WEB_REDIRECT] }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(header_text(&response, "set-cookie").is_none());
    let registered = json_body(response).await;
    let client_id = registered["client_id"].as_str().expect("client id");

    // On the consent page the name is text.
    let state = "\"><script>alert(3)</script>\r\nSet-Cookie: pwned=2";
    let request = AuthRequest::new(&harness, client_id, WEB_REDIRECT).with("state", state);
    let browser = Browser::new();
    let response = harness.authorize(&browser, &request).await;
    assert_eq!(
        response.headers().get_all("set-cookie").iter().count(),
        1,
        "only the server's own cookie"
    );
    assert_eq!(browser.cookies().len(), 1);
    assert!(!browser.cookies().contains_key("pwned"));

    let consent = harness
        .reach_consent(&Browser::new(), &request, test_user())
        .await;
    let lowered = consent.html.to_ascii_lowercase();
    assert!(!lowered.contains("<script"), "{}", consent.html);
    assert!(!lowered.contains("<img"), "{}", consent.html);
    assert!(
        consent
            .html
            .contains("&lt;script&gt;alert(1)&lt;/script&gt;&quot;&gt;&lt;img src=x"),
        "{}",
        consent.html
    );
    assert!(
        !consent.html.contains('\u{202e}'),
        "no text-direction tricks"
    );

    // In the hand-off the state is data in a URL, nothing more.
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    let response = harness.decide(&browser, &consent, "allow").await;
    assert!(response.headers().get("pwned").is_none());
    let cookies: Vec<_> = response.headers().get_all("set-cookie").iter().collect();
    assert_eq!(
        cookies.len(),
        1,
        "only the cleared sign-in cookie: {cookies:?}"
    );
    let (_, html) = page(response).await;
    assert!(!html.to_ascii_lowercase().contains("<script"), "{html}");
    let target = handoff(&html);
    assert_eq!(query_of(&target)["state"], state);
    assert!(!target.contains('\r') && !target.contains('\n') && !target.contains('<'));

    // In an error redirect it is a percent-encoded query value.
    let response = harness
        .authorize(&Browser::new(), &request.clone().with("scope", "admin"))
        .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(response.headers().get("set-cookie").is_none());
    let target = location(&response);
    assert!(
        target.is_ascii() && !target.contains('<') && !target.contains('"'),
        "{target}"
    );
    assert_eq!(query_of(&target)["state"], state);
}

#[tokio::test]
async fn registration_accepts_public_clients_with_sane_redirects_only() {
    let harness = Harness::start_roomy(&["--oauth-public"]).await;
    let register = |body: serde_json::Value| {
        let harness = &harness;
        async move {
            let response = harness.post_json("/register", &body).await;
            match response.status() {
                StatusCode::CREATED => (StatusCode::CREATED, String::new()),
                _ => oauth_error(response).await,
            }
        }
    };

    let bad_redirects = [
        json!([]),
        json!(["http://client.example/callback"]),
        json!(["https://client.example/callback#fragment"]),
        json!(["https://user:pw@client.example/callback"]),
        json!(["javascript:alert(1)"]),
        json!(["data:text/html,hi"]),
        json!(["file:///etc/passwd"]),
        json!(["/relative"]),
        json!(["https://client.example/a b"]),
        json!(["https://client.example/callback\r\nX: y"]),
        json!(["https://client.example\\@evil.example/"]),
        json!(["https://client.example/\u{e9}"]),
        json!(["myapp:callback"]),
        json!(["nodots://callback"]),
        json!([format!("https://client.example/{}", "a".repeat(2_048))]),
        json!(["https://client.example/callback", "http://evil.example/"]),
        json!(
            (0..21)
                .map(|n| format!("https://client.example/{n}"))
                .collect::<Vec<_>>()
        ),
    ];
    for redirect_uris in bad_redirects {
        let (status, error) = register(json!({ "redirect_uris": redirect_uris })).await;
        assert_eq!(
            (status, error.as_str()),
            (StatusCode::BAD_REQUEST, "invalid_redirect_uri"),
            "{redirect_uris}"
        );
    }
    let (status, error) = register(json!({ "client_name": "No redirects" })).await;
    assert_eq!(
        (status, error.as_str()),
        (StatusCode::BAD_REQUEST, "invalid_redirect_uri")
    );

    // Confidential clients, and flows this server does not have.
    for extra in [
        json!({ "token_endpoint_auth_method": "client_secret_basic" }),
        json!({ "token_endpoint_auth_method": "client_secret_post" }),
        json!({ "grant_types": ["client_credentials"] }),
        json!({ "grant_types": ["implicit"] }),
        json!({ "response_types": ["token"] }),
    ] {
        let mut body = json!({ "redirect_uris": [WEB_REDIRECT] });
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        let (status, error) = register(body.clone()).await;
        assert_eq!(
            (status, error.as_str()),
            (StatusCode::BAD_REQUEST, "invalid_client_metadata"),
            "{body}"
        );
    }

    // Not JSON, or not sent as JSON.
    let response = harness
        .http
        .post(harness.url("/register"))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .expect("answer");
    assert_eq!(oauth_error(response).await.1, "invalid_client_metadata");
    let response = harness
        .post_form("/register", &[("redirect_uris", WEB_REDIRECT)])
        .await;
    assert_eq!(oauth_error(response).await.1, "invalid_client_metadata");

    // What real clients register.
    for redirect_uris in [
        json!([WEB_REDIRECT]),
        json!([
            "http://localhost:1234/callback",
            "http://127.0.0.1:1234/callback"
        ]),
        json!(["cursor://anysphere.cursor-mcp/oauth/callback"]),
        json!(["com.example.app:/oauth2redirect"]),
        json!(
            (0..20)
                .map(|n| format!("https://client.example/{n}"))
                .collect::<Vec<_>>()
        ),
    ] {
        let (status, _) = register(json!({ "redirect_uris": redirect_uris })).await;
        assert_eq!(status, StatusCode::CREATED, "{redirect_uris}");
    }

    // A long name is cut, not refused, and unknown members are ignored.
    let response = harness
        .post_json(
            "/register",
            &json!({
                "client_name": "N".repeat(500),
                "redirect_uris": [WEB_REDIRECT],
                "logo_uri": "https://evil.example/logo.png",
                "client_secret": "please"
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let registered = json_body(response).await;
    assert_eq!(
        registered["client_name"]
            .as_str()
            .map(|name| name.chars().count()),
        Some(81),
        "80 characters and an ellipsis"
    );
    assert!(registered.get("logo_uri").is_none());
    assert!(registered.get("client_secret").is_none());
}

#[tokio::test]
async fn endpoints_answer_only_the_methods_they_are_for() {
    let harness = Harness::start(&["--oauth-public"]).await;
    for path in ["/token", "/register", "/revoke", "/authorize/decision"] {
        let response = harness.get(path).await;
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "GET {path}"
        );
    }
    // In particular, a token request in a URL (which would end up in logs
    // and histories) is not a token request.
    let response = harness
        .get("/token?grant_type=refresh_token&refresh_token=smcp_rt_x&client_id=y")
        .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    for path in ["/authorize", "/auth/steam/callback", "/authorize/consent"] {
        let response = harness.post_form(path, &[]).await;
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "POST {path}"
        );
    }
    for path in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/oauth-protected-resource",
    ] {
        let response = harness.post_form(path, &[]).await;
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "POST {path}"
        );
    }
}
