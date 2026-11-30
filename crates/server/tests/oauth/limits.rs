//! Rate limits, caps and sizes: what an anonymous caller can make the
//! server do is bounded, and none of the bounds can be turned against
//! somebody who shows something valid.

use mcp_server_steam::http::oauth::ratelimit::{Limits, Rule};
use reqwest::{Response, StatusCode};
use serde_json::json;
use steam_mcp_core::testing::test_user;

use crate::support::{
    AuthRequest, Browser, ConsentPage, Harness, Setup, Tokens, WEB_REDIRECT, form_body,
    header_text, json_body, location, oauth_error, page, query_of, roomy,
};

/// The option that makes the server count callers by what the proxy says.
const PROXY: [&str; 2] = ["--client-ip-header", "x-forwarded-for"];

/// A private server for the test user, with further arguments.
fn private(extra: &[&str]) -> Setup {
    let owner = test_user().to_string();
    let mut args = vec!["--allowed-steam-id", owner.as_str()];
    args.extend_from_slice(extra);
    Setup::args(&args)
}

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

    // The sign-in pages share a budget for requests that belong to no
    // sign-in.
    let stranger = Browser::new();
    for path in [
        "/auth/steam/callback?tx=x",
        "/authorize/consent?tx=x",
        "/authorize/consent?tx=x",
    ] {
        let (status, _) = page(stranger.get(&harness.url(path)).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let response = stranger
        .post_form(&harness.url("/authorize/decision"), &[("tx", "x")])
        .await;
    assert_eq!(page(response).await.0, StatusCode::BAD_REQUEST);
    assert_limited_page(stranger.get(&harness.url("/authorize/consent?tx=x")).await).await;
    assert_limited_page(
        stranger
            .get(&harness.url("/auth/steam/callback?tx=x"))
            .await,
    )
    .await;
    let response = stranger
        .post_form(&harness.url("/authorize/decision"), &[("tx", "x")])
        .await;
    assert_limited_page(response).await;
    // A sign-in that is under way is not held up by that, from the same
    // address: its requests show their transaction and its cookie.
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    let response = harness.redeem(&request, &code).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second = Tokens::parse(&json_body(response).await);
    assert_limited_page(stranger.get(&harness.url("/authorize/consent?tx=x")).await).await;

    // /authorize: requests count whether or not they get anywhere. (The
    // sign-in above was the first of three.)
    let unknown = AuthRequest::new(&harness, "nobody-registered-this", WEB_REDIRECT);
    for attempt in [&unknown, &request] {
        let response = harness.authorize(&Browser::new(), attempt).await;
        assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    let browser = Browser::new();
    let response = harness.authorize(&browser, &request).await;
    assert!(browser.cookies().is_empty(), "nothing was started");
    assert_limited_page(response).await;

    // /register
    let registration = json!({ "redirect_uris": [WEB_REDIRECT] });
    for _ in 0..2 {
        let response = harness.post_json("/register", &registration).await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    assert_limited(harness.post_json("/register", &registration).await).await;

    // /token and /revoke share a budget for requests that fail.
    for _ in 0..2 {
        let response = harness.refresh(&request.client_id, "not-a-token").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_limited(harness.refresh(&request.client_id, "not-a-token").await).await;
    assert_limited(
        harness
            .post_form("/revoke", &[("token", "not-a-token")])
            .await,
    )
    .await;
    // What is valid is served all the same: a refresh token rotates, a
    // token is revoked.
    let response = harness.refresh(&request.client_id, &tokens.refresh).await;
    assert_eq!(response.status(), StatusCode::OK);
    let tokens = Tokens::parse(&json_body(response).await);
    let response = harness
        .post_form("/revoke", &[("token", &second.access)])
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        harness.status_with(&second.access).await,
        StatusCode::UNAUTHORIZED,
        "revoked"
    );

    // /mcp: guessing tokens stops being answered, but a token that is
    // valid is served whatever came from its address before.
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
    assert_eq!(
        harness.status_with("guess-1").await,
        StatusCode::UNAUTHORIZED
    );
    let shaped_guess = format!("smcp_at_{}", "A".repeat(43));
    for guess in ["guess-3", shaped_guess.as_str(), second.access.as_str()] {
        let response = harness.mcp(Some(guess), "tools/list", json!({})).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{guess}");
        assert!((1..=60).contains(&retry_after(&response)));
    }
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
    // A request without a token still learns where to sign in.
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

    // A minute later everything is answered for what it is again.
    harness.clock().advance(60);
    assert_eq!(
        harness.status_with("guess-4").await,
        StatusCode::UNAUTHORIZED
    );
    let response = harness.post_json("/register", &registration).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = harness.refresh(&request.client_id, "not-a-token").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let (status, _) = page(stranger.get(&harness.url("/authorize/consent?tx=x")).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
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
    // IPv6 callers are counted by the /56 a provider hands to one line,
    // not by address and not by /64.
    assert_eq!(register_from(&harness, Some("2001:db8:1:2::1")).await, ok);
    for same_line in [
        "2001:db8:1:2:ffff::2",
        "2001:db8:1:3::1",
        "2001:db8:1:ff::1",
    ] {
        assert_eq!(
            register_from(&harness, Some(same_line)).await,
            limited,
            "{same_line}"
        );
    }
    assert_eq!(register_from(&harness, Some("2001:db8:1:100::1")).await, ok);
    // A request that did not come through the proxy, or whose header is
    // not an address, counts for the connection's peer.
    assert_eq!(register_from(&harness, None).await, ok);
    assert_eq!(register_from(&harness, Some("unknown")).await, limited);

    // With a CDN in front of the proxy the last entry is the CDN, and the
    // operator says so: the entry before it counts.
    let setup = Setup::args(&[
        "--oauth-public",
        "--client-ip-header",
        "x-forwarded-for",
        "--client-ip-hops",
        "2",
    ]);
    let harness = Harness::start_with(setup.limits(limits)).await;
    let cdn = "192.0.2.10";
    let through_cdn = |client: &str| format!("{client}, {cdn}");
    assert_eq!(
        register_from(&harness, Some(&through_cdn("203.0.113.1"))).await,
        ok
    );
    assert_eq!(
        register_from(&harness, Some(&through_cdn("203.0.113.1"))).await,
        limited
    );
    assert_eq!(
        register_from(&harness, Some(&through_cdn("203.0.113.2"))).await,
        ok
    );
    // What the client wrote itself is further left and still ignored.
    assert_eq!(
        register_from(&harness, Some(&through_cdn("203.0.113.9, 203.0.113.2"))).await,
        limited
    );
}

/// A request to `/authorize` as forwarded for `caller` (or as it arrives
/// without a proxy saying anything).
async fn authorize_from(
    harness: &Harness,
    request: &AuthRequest,
    caller: Option<&str>,
) -> Response {
    let query = form_body(
        &request
            .params
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect::<Vec<_>>(),
    );
    let mut builder = harness
        .http
        .get(harness.url(&format!("/authorize?{query}")));
    if let Some(caller) = caller {
        builder = builder.header("x-forwarded-for", caller);
    }
    builder.send().await.expect("answer")
}

/// Starts a sign-in as forwarded for `caller`: the browser that holds its
/// cookie, and where Steam is to send the user back to.
async fn begin_from(
    harness: &Harness,
    request: &AuthRequest,
    caller: Option<&str>,
) -> (Browser, String) {
    let browser = Browser::new();
    let response = authorize_from(harness, request, caller).await;
    assert_eq!(response.status(), StatusCode::FOUND, "{caller:?}");
    let cookie = header_text(&response, "set-cookie").expect("the sign-in cookie");
    let (pair, _) = cookie.split_once(';').expect("attributes");
    let (name, value) = pair.split_once('=').expect("name=value");
    browser.set_cookie(name, value);
    let target = location(&response);
    (browser, query_of(&target)["openid.return_to"].clone())
}

/// Comes back from Steam as the test user. The status says whether the
/// sign-in was still there.
async fn return_from_steam(harness: &Harness, browser: &Browser, return_to: &str) -> Response {
    let callback = harness.steam().sign_in(return_to, test_user());
    browser.get(&harness.local(&callback)).await
}

#[tokio::test]
async fn a_full_table_of_unfinished_sign_ins_gives_up_the_oldest_and_refuses_nobody() {
    let limits = Limits {
        max_pending_per_caller: 2,
        max_pending_authorizations: 3,
        ..roomy()
    };
    let mut args = vec!["--oauth-public"];
    args.extend_from_slice(&PROXY);
    let harness = Harness::start_with(Setup::args(&args).limits(limits)).await;
    let request = harness.web_client().await;
    let (alice, bob, carol) = (
        Some("203.0.113.1"),
        Some("203.0.113.2"),
        Some("203.0.113.3"),
    );
    let gone = |response: Response| async move {
        let (status, html) = page(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(html.contains("expired or was already completed"), "{html}");
    };

    // One caller has room for two sign-ins. A third is started all the
    // same, and takes the place of that caller's oldest.
    let (a1, a1_return) = begin_from(&harness, &request, alice).await;
    let (_a2, _) = begin_from(&harness, &request, alice).await;
    let (a3, a3_return) = begin_from(&harness, &request, alice).await;
    gone(return_from_steam(&harness, &a1, &a1_return).await).await;

    // The server as a whole has room for three. Another caller's sign-ins
    // are started all the same, and take the place of the oldest ones
    // that nobody has come back from Steam for.
    let (b1, b1_return) = begin_from(&harness, &request, bob).await;
    // Alice comes back from Steam with her third: that one now counts
    // for more than those that are still out.
    let response = return_from_steam(&harness, &a3, &a3_return).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let consent_url = location(&response);
    let (b2, b2_return) = begin_from(&harness, &request, bob).await;
    let (c1, c1_return) = begin_from(&harness, &request, carol).await;
    let (c2, c2_return) = begin_from(&harness, &request, carol).await;
    // Three are kept: the two newest, and Alice's, which is older than
    // every other one but past Steam. She finishes it.
    let (status, html) = page(a3.get(&harness.url(&consent_url)).await).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let consent = ConsentPage::parse(html);
    let (status, _) = page(harness.decide(&a3, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::OK);
    // The older ones that were still out made way; the newest are there.
    gone(return_from_steam(&harness, &b1, &b1_return).await).await;
    gone(return_from_steam(&harness, &b2, &b2_return).await).await;
    for (browser, return_to) in [(&c1, &c1_return), (&c2, &c2_return)] {
        let response = return_from_steam(&harness, browser, return_to).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
    }

    // The ones nobody finishes go away after ten minutes by themselves.
    harness.clock().advance(601);
    let (late, late_return) = begin_from(&harness, &request, alice).await;
    let response = return_from_steam(&harness, &late, &late_return).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn junk_tokens_never_lock_out_a_valid_one() {
    // Without the proxy header every caller has the proxy's address; with
    // it, callers behind one address (an office, a hosted client) still
    // share theirs. Either way the owner and the junk come from one place.
    for extra in [&[][..], &PROXY[..]] {
        let harness = Harness::start_with(private(extra)).await;
        let (_, owner) = harness.sign_in(test_user()).await;
        let status_from_shared_address = |token: String| {
            let builder = harness
                .mcp_request("tools/list", json!({}))
                .bearer_auth(token)
                .header("x-forwarded-for", "160.79.104.10");
            async move { builder.send().await.expect("answer").status() }
        };
        for minute in 0..2 {
            let mut refused = Vec::new();
            for n in 0..40 {
                // Half of the junk looks like a token, half like nothing.
                let junk = if n % 2 == 0 {
                    format!("smcp_at_junk{n}")
                } else {
                    format!("smcp_at_{n:A>43}")
                };
                refused.push(status_from_shared_address(junk).await);
            }
            // Twenty failures a minute are answered as such, the rest is
            // told to slow down ...
            assert!(
                refused[..20]
                    .iter()
                    .all(|status| *status == StatusCode::UNAUTHORIZED)
            );
            assert!(
                refused[20..]
                    .iter()
                    .all(|status| *status == StatusCode::TOO_MANY_REQUESTS)
            );
            // ... and the owner's token is served as if nothing had happened.
            assert_eq!(
                status_from_shared_address(owner.access.clone()).await,
                StatusCode::OK,
                "minute {minute}, {extra:?}"
            );
            harness.clock().advance(61);
        }
    }
}

#[tokio::test]
async fn without_the_proxy_header_a_burst_of_sign_in_starts_stops_nobody_who_is_signing_in() {
    // No `--client-ip-header`: every request counts as the same caller.
    let harness = Harness::start_with(private(&[])).await;
    let request = harness.web_client().await;

    // The owner starts signing in and is at Steam.
    let (owner, owner_return) = begin_from(&harness, &request, None).await;
    // Somebody starts sign-ins they never finish, more than one caller
    // could have under way if callers could be told apart.
    for n in 0..25 {
        let response = authorize_from(&harness, &request, None).await;
        assert_eq!(response.status(), StatusCode::FOUND, "request {n}");
    }
    // A new sign-in still starts ...
    let (another, another_return) = begin_from(&harness, &request, None).await;
    // ... and when the shared budget of the minute is spent (thirty
    // starts), further starts are told to wait: that is what one address
    // for everybody means.
    for _ in 0..3 {
        authorize_from(&harness, &request, None).await;
    }
    assert_limited_page(authorize_from(&harness, &request, None).await).await;
    // Whoever is in the middle of signing in is not affected by any of
    // it: the owner's sign-in, the oldest of them all, was not dropped
    // and is not refused.
    for (browser, return_to) in [(&owner, &owner_return), (&another, &another_return)] {
        let response = return_from_steam(&harness, browser, return_to).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let (status, html) = page(browser.get(&harness.url(&location(&response))).await).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let consent = ConsentPage::parse(html);
        let (status, _) = page(harness.decide(browser, &consent, "allow").await).await;
        assert_eq!(status, StatusCode::OK);
    }
    // Ten minutes of the same do not change that either.
    for _ in 0..10 {
        harness.clock().advance(60);
        for _ in 0..30 {
            authorize_from(&harness, &request, None).await;
        }
    }
    harness.clock().advance(60);
    harness.tokens_for(&request, test_user()).await;
}

#[tokio::test]
async fn the_addresses_of_one_ipv6_line_are_one_caller() {
    let harness = Harness::start_with(private(&PROXY)).await;
    let request = harness.web_client().await;

    // Fifty /64 networks of one /56, the block a provider gives a single
    // home line: together they get what one caller gets.
    let mut started = 0;
    for subnet in 0..50 {
        let caller = format!("2001:db8:77:{subnet:x}::1");
        for _ in 0..2 {
            let response = authorize_from(&harness, &request, Some(&caller)).await;
            match response.status() {
                StatusCode::FOUND => started += 1,
                StatusCode::TOO_MANY_REQUESTS => {}
                other => panic!("unexpected {other}"),
            }
        }
    }
    assert_eq!(started, 30, "the budget of one caller for a minute");

    // Nobody else notices: not an IPv4 caller, not the line next door.
    for other in ["198.51.100.7", "2001:db8:77:100::1"] {
        let (browser, return_to) = begin_from(&harness, &request, Some(other)).await;
        let response = return_from_steam(&harness, &browser, &return_to).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{other}");
    }
}

#[tokio::test]
async fn one_caller_cannot_use_up_the_metadata_fetches_of_everybody() {
    let harness = Harness::start_with(private(&PROXY)).await;
    let client_id = "https://client.example/oauth/client.json";
    harness.world.documents.publish(
        client_id,
        &json!({
            "client_id": client_id,
            "client_name": "Honest Client",
            "redirect_uris": [WEB_REDIRECT],
        }),
    );
    let honest = AuthRequest::new(&harness, client_id, WEB_REDIRECT);

    // One address names a made-up metadata URL with every request.
    for n in 0..30 {
        let junk = format!("https://junk{n}.example/c.json");
        let request = AuthRequest::new(&harness, &junk, WEB_REDIRECT);
        let response = authorize_from(&harness, &request, Some("203.0.113.66")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        harness.world.documents.fetches(),
        10,
        "a caller's own budget, not the server's"
    );

    // A client that publishes a real document is fetched for a user who
    // comes from somewhere else, and the sign-in starts.
    let (_, return_to) = begin_from(&harness, &honest, Some("198.51.100.7")).await;
    assert!(
        return_to.contains("/auth/steam/callback?tx="),
        "{return_to}"
    );
    assert_eq!(harness.world.documents.fetches(), 11);
    // A made-up URL that was fetched once is remembered as a failure for
    // a while: asking again, from anywhere, costs no second fetch.
    let again = AuthRequest::new(&harness, "https://junk0.example/c.json", WEB_REDIRECT);
    let response = authorize_from(&harness, &again, Some("198.51.100.7")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(harness.world.documents.fetches(), 11);
}

#[tokio::test]
async fn a_full_limiter_table_does_not_turn_new_callers_away() {
    let limits = Limits {
        // As if the default of ten thousand had been reached.
        max_tracked_callers: 50,
        ..Limits::default()
    };
    let harness = Harness::start_with(private(&PROXY).limits(limits)).await;
    let (request, owner) = harness.sign_in(test_user()).await;

    let token_from = |caller: String, form: Vec<(&'static str, String)>| {
        let pairs: Vec<(&str, &str)> = form
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let builder = harness
            .http
            .post(harness.url("/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-forwarded-for", caller)
            .body(form_body(&pairs));
        async move { builder.send().await.expect("answer").status() }
    };
    // Many callers, each with one request that fails: far more than the
    // table has room for. Each is answered for what it sent.
    for n in 0..300u32 {
        let caller = format!("2001:db8:{n:x}00::1");
        let status = token_from(caller, vec![("grant_type", "x".to_owned())]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "caller {n}");
    }
    // A caller the table has never seen, with something valid: the
    // owner's client refreshing from its own address.
    let status = token_from(
        "160.79.104.10".to_owned(),
        vec![
            ("grant_type", "refresh_token".to_owned()),
            ("refresh_token", owner.refresh.clone()),
            ("client_id", request.client_id.clone()),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // And one with something invalid is told so, not told to wait.
    let status = token_from(
        "198.51.100.7".to_owned(),
        vec![("grant_type", "x".to_owned())],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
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
