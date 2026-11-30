//! Rate limits, caps and sizes: what an anonymous caller can make the
//! server do is bounded.

use mcp_server_steam::http::oauth::ratelimit::{Limits, Rule};
use reqwest::{Response, StatusCode};
use serde_json::json;
use steam_mcp_core::testing::test_user;

use crate::support::{
    AuthRequest, Browser, Harness, Setup, WEB_REDIRECT, form_body, header_text, json_body,
    location, oauth_error, page, query_of, roomy,
};

fn retry_after(response: &Response) -> u64 {
    header_text(response, "retry-after")
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or_else(|| panic!("Retry-After on {}", response.status()))
}

/// A JSON endpoint's "slow down".
async fn assert_limited(response: Response) {
    let wait = retry_after(&response);
    assert!((1..=60).contains(&wait), "{wait}");
    assert_eq!(
        oauth_error(response).await,
        (
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable".to_owned()
        )
    );
}

/// A page's "slow down".
async fn assert_limited_page(response: Response) {
    let wait = retry_after(&response);
    assert!((1..=60).contains(&wait), "{wait}");
    let (status, html) = page(response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(html.contains("<h1>Too many requests</h1>"), "{html}");
}

#[tokio::test]
async fn every_endpoint_has_a_budget_per_address() {
    let limits = Limits {
        authorize: Rule::per_minute(3),
        login: Rule::per_minute(4),
        register: Rule::per_minute(2),
        token: Rule::per_minute(2),
        failed_bearer: Rule::per_minute(2),
        ..Limits::default()
    };
    let harness = Harness::start_with(Setup::args(&["--oauth-public"]).limits(limits)).await;
    // One sign-in fits into these limits. Then the minute passes.
    let (request, tokens) = harness.sign_in(test_user()).await;
    harness.clock().advance(60);

    // /register
    let registration = json!({ "redirect_uris": [WEB_REDIRECT] });
    for _ in 0..2 {
        let response = harness.post_json("/register", &registration).await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    assert_limited(harness.post_json("/register", &registration).await).await;

    // /authorize: requests count whether or not they get anywhere.
    let unknown = AuthRequest::new(&harness, "nobody-registered-this", WEB_REDIRECT);
    for attempt in [&unknown, &request, &unknown] {
        let response = harness.authorize(&Browser::new(), attempt).await;
        assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    let browser = Browser::new();
    let response = harness.authorize(&browser, &request).await;
    assert!(browser.cookies().is_empty(), "nothing was started");
    assert_limited_page(response).await;

    // /token and /revoke share a budget.
    for _ in 0..2 {
        let response = harness.refresh(&request.client_id, "not-a-token").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_limited(harness.refresh(&request.client_id, &tokens.refresh).await).await;
    assert_limited(
        harness
            .post_form("/revoke", &[("token", &tokens.access)])
            .await,
    )
    .await;

    // The sign-in pages share one too.
    let browser = Browser::new();
    for path in [
        "/auth/steam/callback?tx=x",
        "/authorize/consent?tx=x",
        "/authorize/consent?tx=x",
    ] {
        let (status, _) = page(browser.get(&harness.url(path)).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let response = browser
        .post_form(&harness.url("/authorize/decision"), &[("tx", "x")])
        .await;
    assert_eq!(page(response).await.0, StatusCode::BAD_REQUEST);
    assert_limited_page(browser.get(&harness.url("/authorize/consent?tx=x")).await).await;
    assert_limited_page(browser.get(&harness.url("/auth/steam/callback?tx=x")).await).await;
    let response = browser
        .post_form(&harness.url("/authorize/decision"), &[("tx", "x")])
        .await;
    assert_limited_page(response).await;

    // /mcp: guessing tokens stops being answered. Until the minute is
    // over that address is not served with a token at all, but a request
    // without one still learns where to sign in.
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
    for guess in ["guess-1", "guess-2"] {
        assert_eq!(harness.status_with(guess).await, StatusCode::UNAUTHORIZED);
    }
    for token in ["guess-3", tokens.access.as_str()] {
        let response = harness.mcp(Some(token), "tools/list", json!({})).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!((1..=60).contains(&retry_after(&response)));
    }
    let response = harness.mcp(None, "tools/list", json!({})).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // Discovery is not limited.
    for path in [
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server",
        "/healthz",
    ] {
        assert_eq!(harness.get(path).await.status(), StatusCode::OK, "{path}");
    }

    // A minute later everything is served again, and what was refused
    // meanwhile was not consumed.
    harness.clock().advance(60);
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
    let response = harness.post_json("/register", &registration).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = harness.refresh(&request.client_id, &tokens.refresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    harness.begin(&Browser::new(), &request).await;
}

/// A request to `/register` as the proxy would forward it.
async fn register_from(harness: &Harness, forwarded: Option<&str>) -> StatusCode {
    let mut builder = harness
        .http
        .post(harness.url("/register"))
        .json(&json!({ "redirect_uris": [WEB_REDIRECT] }));
    if let Some(forwarded) = forwarded {
        builder = builder.header("x-forwarded-for", forwarded);
    }
    builder.send().await.expect("answer").status()
}

#[tokio::test]
async fn behind_a_proxy_callers_are_told_apart_by_the_header_the_operator_names() {
    let limits = Limits {
        register: Rule::per_minute(1),
        ..Limits::default()
    };
    let (ok, limited) = (StatusCode::CREATED, StatusCode::TOO_MANY_REQUESTS);

    // Without the option the header is just something a client sent.
    let harness = Harness::start_with(Setup::args(&["--oauth-public"]).limits(limits)).await;
    assert_eq!(register_from(&harness, Some("203.0.113.1")).await, ok);
    assert_eq!(register_from(&harness, Some("203.0.113.2")).await, limited);
    assert_eq!(register_from(&harness, None).await, limited);

    let setup = Setup::args(&["--oauth-public", "--client-ip-header", "X-Forwarded-For"]);
    let harness = Harness::start_with(setup.limits(limits)).await;
    assert_eq!(register_from(&harness, Some("203.0.113.1")).await, ok);
    assert_eq!(register_from(&harness, Some("203.0.113.1")).await, limited);
    assert_eq!(register_from(&harness, Some("203.0.113.2")).await, ok);
    // Only the last entry is the proxy's word. What a client puts in
    // front of it does not buy a new budget...
    assert_eq!(
        register_from(&harness, Some("198.51.100.7, 203.0.113.1")).await,
        limited
    );
    assert_eq!(
        register_from(&harness, Some("203.0.113.3, 203.0.113.2")).await,
        limited
    );
    // ...and does not spend somebody else's.
    assert_eq!(
        register_from(&harness, Some("203.0.113.3, 203.0.113.4")).await,
        ok
    );
    assert_eq!(register_from(&harness, Some("203.0.113.3")).await, ok);
    // IPv6 callers are counted by network, not by address.
    assert_eq!(register_from(&harness, Some("2001:db8:1:2::1")).await, ok);
    assert_eq!(
        register_from(&harness, Some("2001:db8:1:2:ffff::2")).await,
        limited
    );
    assert_eq!(register_from(&harness, Some("2001:db8:1:3::1")).await, ok);
    // A request that did not come through the proxy, or whose header is
    // not an address, counts for the connection's peer.
    assert_eq!(register_from(&harness, None).await, ok);
    assert_eq!(register_from(&harness, Some("unknown")).await, limited);
}

/// A request to `/authorize` as forwarded for `caller`: where it led.
async fn begin_from(harness: &Harness, request: &AuthRequest, caller: &str) -> (Browser, String) {
    let browser = Browser::new();
    let query = form_body(
        &request
            .params
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<_>>(),
    );
    let response = harness
        .http
        .get(harness.url(&format!("/authorize?{query}")))
        .header("x-forwarded-for", caller)
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status(), StatusCode::FOUND);
    if let Some(cookie) = header_text(&response, "set-cookie") {
        let (pair, _) = cookie.split_once(';').expect("attributes");
        let (name, value) = pair.split_once('=').expect("name=value");
        browser.set_cookie(name, value);
    }
    (browser, location(&response))
}

fn is_refusal(target: &str) -> bool {
    let answer = query_of(target);
    match answer.get("error").map(String::as_str) {
        Some("temporarily_unavailable") => {
            assert_eq!(answer["state"], "state-1");
            true
        }
        Some(other) => panic!("unexpected error {other}"),
        None => {
            assert!(answer.contains_key("openid.return_to"), "{target}");
            false
        }
    }
}

#[tokio::test]
async fn unfinished_sign_ins_are_capped_per_caller_and_in_total() {
    let limits = Limits {
        max_pending_per_caller: 2,
        max_pending_authorizations: 3,
        ..roomy()
    };
    let setup = Setup::args(&["--oauth-public", "--client-ip-header", "x-forwarded-for"]);
    let harness = Harness::start_with(setup.limits(limits)).await;
    let request = harness.web_client().await;
    let (alice, bob, carol) = ("203.0.113.1", "203.0.113.2", "203.0.113.3");

    // One caller may have two sign-ins under way. The third is answered
    // to the client, which can show it.
    let (first, target) = begin_from(&harness, &request, alice).await;
    assert!(!is_refusal(&target));
    let first_return = query_of(&target)["openid.return_to"].clone();
    let (_, target) = begin_from(&harness, &request, alice).await;
    assert!(!is_refusal(&target));
    let (refused, target) = begin_from(&harness, &request, alice).await;
    assert!(is_refusal(&target));
    assert!(refused.cookies().is_empty(), "nothing was started");

    // That does not concern another caller, until the server as a whole
    // has as many as it is willing to keep.
    let (_, target) = begin_from(&harness, &request, bob).await;
    assert!(!is_refusal(&target));
    let (_, target) = begin_from(&harness, &request, bob).await;
    assert!(is_refusal(&target), "three are under way");
    let (_, target) = begin_from(&harness, &request, carol).await;
    assert!(is_refusal(&target));

    // Finishing one makes room for one.
    let callback = harness.steam().sign_in(&first_return, test_user());
    let response = first.get(&harness.local(&callback)).await;
    let consent_url = location(&response);
    let (_, html) = page(first.get(&harness.url(&consent_url)).await).await;
    let consent = crate::support::ConsentPage::parse(html);
    let (status, _) = page(harness.decide(&first, &consent, "deny").await).await;
    assert_eq!(status, StatusCode::OK);
    let (_, target) = begin_from(&harness, &request, carol).await;
    assert!(!is_refusal(&target));
    let (_, target) = begin_from(&harness, &request, carol).await;
    assert!(is_refusal(&target));

    // And the ones nobody finishes go away after ten minutes.
    harness.clock().advance(601);
    for caller in [alice, alice, bob] {
        let (_, target) = begin_from(&harness, &request, caller).await;
        assert!(!is_refusal(&target), "{caller}");
    }
    let (_, target) = begin_from(&harness, &request, carol).await;
    assert!(is_refusal(&target));
}

#[tokio::test]
async fn oversized_requests_are_refused_before_they_are_read() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let (request, tokens) = harness.sign_in(test_user()).await;
    let big = "x".repeat(17 * 1024);

    let response = harness
        .post_json(
            "/register",
            &json!({ "client_name": big, "redirect_uris": [WEB_REDIRECT] }),
        )
        .await;
    assert_eq!(
        oauth_error(response).await,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_client_metadata".to_owned()
        )
    );

    for path in ["/token", "/revoke"] {
        let response = harness
            .post_form(
                path,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &tokens.refresh),
                    ("token", &tokens.access),
                    ("client_id", &request.client_id),
                    ("padding", &big),
                ],
            )
            .await;
        assert_eq!(
            oauth_error(response).await,
            (StatusCode::PAYLOAD_TOO_LARGE, "invalid_request".to_owned()),
            "{path}"
        );
    }
    // Neither request did what its readable part asked for.
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);

    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    let response = browser
        .post_form(
            &harness.url("/authorize/decision"),
            &[
                ("tx", &consent.tx),
                ("csrf", &consent.csrf),
                ("decision", "allow"),
                ("padding", &big),
            ],
        )
        .await;
    let (status, html) = page(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!html.contains("smcp_ac_"), "{html}");
    // The decision was not made: the form as the page built it works.
    let (status, _) = page(harness.decide(&browser, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::OK);

    // Long values in requests of acceptable size.
    let long_id = "c".repeat(1_025);
    let response = harness.refresh(&long_id, &tokens.refresh).await;
    assert_eq!(
        oauth_error(response).await,
        (StatusCode::BAD_REQUEST, "invalid_client".to_owned())
    );
    let response = harness.refresh(&request.client_id, &"r".repeat(257)).await;
    assert_eq!(
        oauth_error(response).await,
        (StatusCode::BAD_REQUEST, "invalid_grant".to_owned())
    );
    let response = harness.refresh(&request.client_id, &tokens.refresh).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "and the token was not spent"
    );
    let body = json_body(response).await;
    assert!(body["access_token"].is_string());
}
