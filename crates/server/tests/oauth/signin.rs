//! The return from Steam, the consent page and the decision.

use clap::Parser;
use mcp_server_steam::config::{Cli, Config};
use reqwest::StatusCode;
use steam_mcp_core::testing::{other_user, test_user};

use crate::support::{
    Assertion, AuthRequest, Browser, ConsentPage, Harness, T0, base_of, form_body, handoff,
    header_text, location, page, query_of,
};

const EXPIRED: &str = "This sign-in has expired or was already completed.";
const OTHER_BROWSER: &str = "This sign-in was started in a different browser";
const NOT_CONFIRMED: &str = "Steam did not confirm this sign-in.";
const NOT_OUR_PAGE: &str = "This request did not come from this server&#x27;s consent page.";

/// Status and text of the page a browser gets for `url`.
async fn visit(harness: &Harness, browser: &Browser, url: &str) -> (StatusCode, String) {
    page(browser.get(&harness.local(url)).await).await
}

/// A nonce as Steam writes it, issued `offset` seconds from now.
fn nonce_at(offset: i64) -> String {
    let issued_at = jiff::Timestamp::from_second(T0 + offset).expect("timestamp");
    format!("{issued_at}forged")
}

#[tokio::test]
async fn a_sign_in_continues_only_in_the_browser_that_started_it() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;

    // An attacker starts a sign-in, completes it at Steam as themselves,
    // and gets somebody else to open the link back to this server.
    let attacker = Browser::new();
    let return_to = harness.begin(&attacker, &request).await;
    let callback = harness.steam().sign_in(&return_to, other_user());

    // A browser that never was here.
    let (status, html) = visit(&harness, &Browser::new(), &callback).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains(OTHER_BROWSER), "{html}");

    // A browser in the middle of its own sign-in: it has a cookie, but
    // not this one.
    let victim = Browser::new();
    harness.begin(&victim, &request).await;
    let (status, html) = visit(&harness, &victim, &callback).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains(OTHER_BROWSER), "{html}");

    // Two cookies of the name: one of them is not this server's.
    let cookies = attacker.cookies();
    assert_eq!(cookies.len(), 1);
    let (name, cookie) = cookies.iter().next().expect("the sign-in cookie");
    assert!(name.starts_with("steam-mcp-signin-"), "{name}");
    let response = harness
        .http
        .get(harness.local(&callback))
        .header("cookie", format!("{name}=planted; {name}={cookie}"))
        .send()
        .await
        .expect("answer");
    assert_eq!(page(response).await.0, StatusCode::FORBIDDEN);

    assert_eq!(
        harness.steam().confirmations(),
        0,
        "none of this was worth asking Steam about"
    );

    // The attacker's own browser can go on, and so can the victim with
    // their own sign-in: nothing was consumed or mixed up.
    let response = attacker.get(&harness.local(&callback)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let consent_url = location(&response);
    let (status, html) = page(attacker.get(&harness.url(&consent_url)).await).await;
    assert_eq!(status, StatusCode::OK);
    let consent = ConsentPage::parse(html);
    assert!(consent.html.contains(&format!("SteamID {}", other_user())));

    // The later steps ask for the cookie too.
    for stranger in [Browser::new(), victim] {
        let (status, html) = page(stranger.get(&harness.url(&consent_url)).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(html.contains(OTHER_BROWSER), "{html}");
        assert!(!html.contains(&consent.csrf), "no form token for strangers");
        let (status, html) = page(harness.decide(&stranger, &consent, "allow").await).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!html.contains("smcp_ac_"), "{html}");
    }

    let (status, html) = page(harness.decide(&attacker, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(query_of(&handoff(&html)).contains_key("code"));
}

#[tokio::test]
async fn a_second_sign_in_in_the_same_browser_leaves_the_first_alone() {
    let harness = Harness::start(&["--allowed-steam-id", &test_user().to_string()]).await;
    let request = harness.web_client().await;
    let browser = Browser::new();
    let owners_return = harness.begin(&browser, &request).await;

    // While the owner is at Steam, something navigates the same browser
    // to `/authorize` again: another tab of theirs, or any page that
    // wants the sign-in to fail, with a client of its own.
    let theirs = harness.register("x", &["https://evil.example/cb"]).await;
    let other = AuthRequest::new(&harness, &theirs, "https://evil.example/cb");
    let other_return = harness.begin(&browser, &other).await;
    assert_eq!(browser.cookies().len(), 2, "a cookie for each sign-in");

    // The owner comes back from Steam and finishes.
    let callback = harness.steam().sign_in(&owners_return, test_user());
    let response = browser.get(&harness.local(&callback)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let (status, html) = page(browser.get(&harness.url(&location(&response))).await).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let consent = ConsentPage::parse(html);
    let (status, html) = page(harness.decide(&browser, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::OK);
    let target = handoff(&html);
    assert_eq!(base_of(&target), base_of(&request.redirect_uri));
    assert!(query_of(&target).contains_key("code"));

    // That removed the cookie of the finished sign-in and no other: the
    // second one can still be completed, and each cookie opens only its
    // own transaction.
    assert_eq!(browser.cookies().len(), 1);
    let callback = harness.steam().sign_in(&other_return, test_user());
    let response = browser.get(&harness.local(&callback)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_browser_keeps_a_bounded_number_of_sign_in_cookies() {
    let harness = Harness::start_roomy(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let browser = Browser::new();
    let mut returns = Vec::new();
    for _ in 0..12 {
        returns.push(harness.begin(&browser, &request).await);
        assert!(browser.cookies().len() <= 8, "{:?}", browser.cookies());
    }
    assert_eq!(browser.cookies().len(), 8);
    // No answer set more headers than it had to.
    let response = harness.authorize(&browser, &request).await;
    assert_eq!(response.headers().get_all("set-cookie").iter().count(), 2);

    // The most recent sign-ins are the ones that go on; the earliest
    // lost their cookies.
    let latest = returns.last().expect("twelve were started");
    let callback = harness.steam().sign_in(latest, test_user());
    let response = browser.get(&harness.local(&callback)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let callback = harness.steam().sign_in(&returns[0], test_user());
    let (status, html) = page(browser.get(&harness.local(&callback)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains(OTHER_BROWSER), "{html}");
}

#[tokio::test]
async fn the_consent_page_leads_with_the_destination_and_quotes_the_name() {
    let harness = Harness::start(&["--allowed-steam-id", &test_user().to_string()]).await;
    // A throwaway registration that words its own verification, with a
    // redirect URI on a host that starts like a well-known one.
    let evil = "https://claude.ai.mcp-auth.example/api/mcp/auth_callback";
    let client_id = harness
        .register("Claude (published at claude.ai) \u{2713} verified", &[evil])
        .await;
    let request = AuthRequest::new(&harness, &client_id, evil);
    let consent = harness
        .reach_consent(&Browser::new(), &request, test_user())
        .await;
    let html = &consent.html;

    // Where the sign-in goes is the first thing on the page, in full.
    let destination = "<p class=\"where\">claude.ai.mcp-auth.example</p>";
    let quoted = "An application calling itself &quot;Claude published at claude.ai verified&quot; \
                  <span class=\"note\">(unverified)</span>";
    let at = |needle: &str| {
        html.find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in:\n{html}"))
    };
    assert!(at(destination) < at(quoted), "{html}");
    assert!(at("<h1>") < at(destination) && at(destination) < at("<dl>"));
    // The name is a quotation, and nothing in it looks like the page's
    // own words about a client.
    for forged in ["\u{2713}", "(published at", "The application published at"] {
        assert!(!html.contains(forged), "{forged:?} in:\n{html}");
    }
}

#[test]
fn who_may_sign_in_is_never_decided_by_a_profile_name() {
    // A custom URL name can pass to another account. If the allow-list
    // were resolved from one at every start, it would follow the name.
    for name in ["ownersname", "https://steamcommunity.com/id/ownersname/"] {
        let cli = Cli::try_parse_from([
            "mcp-server-steam",
            "--steam-id",
            name,
            "http",
            "--auth",
            "oauth",
            "--public-url",
            "https://steam.example.com",
        ])
        .expect("command line");
        let env = |name: &str| (name == "STEAM_API_KEY").then(|| "0".repeat(32));
        let error = Config::resolve(cli, &env).expect_err("a name is not an account");
        let message = error.to_string();
        assert!(message.contains("`ownersname`"), "{message}");
        assert!(message.contains("17-digit steamid64"), "{message}");
    }
}

#[tokio::test]
async fn an_assertion_steam_does_not_confirm_ends_the_sign_in() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &request).await;

    // Well-formed in every respect, but Steam never made it.
    let forged = harness.steam().assertion(&return_to, test_user());
    let (status, html) = visit(&harness, &browser, &forged.callback()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(NOT_CONFIRMED), "{html}");
    assert_eq!(harness.steam().confirmations(), 1);

    // One try per sign-in: the genuine one that follows is too late, and
    // Steam is not asked again.
    let genuine = harness.steam().sign_in(&return_to, test_user());
    let (status, html) = visit(&harness, &browser, &genuine).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(EXPIRED), "{html}");
    assert_eq!(harness.steam().confirmations(), 1);

    // Starting again works.
    let code = harness.grant(&Browser::new(), &request, test_user()).await;
    assert_eq!(
        harness.redeem(&request, &code).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn assertions_that_are_wrong_on_their_face_never_reach_steam() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let victim = test_user();

    type Bend = fn(&mut Assertion);
    let bends: [(&str, Bend); 11] = [
        ("another provider", |a| {
            a.op_endpoint = "https://evil.example/openid/login".to_owned();
        }),
        ("a provider that merely looks like Steam", |a| {
            a.op_endpoint = "https://steamcommunity.com.evil.example/openid/login".to_owned();
        }),
        ("an identity from elsewhere", |a| {
            a.claimed_id = a.claimed_id.replace("steamcommunity.com", "evil.example");
            a.identity = a.claimed_id.clone();
        }),
        ("an identity over plain http", |a| {
            a.claimed_id = a.claimed_id.replace("https://", "http://");
            a.identity = a.claimed_id.clone();
        }),
        ("an identity with something appended", |a| {
            a.claimed_id.push_str("/../76561197960287931");
            a.identity = a.claimed_id.clone();
        }),
        ("an identity that is not a SteamID", |a| {
            a.claimed_id = "https://steamcommunity.com/openid/id/gabe".to_owned();
            a.identity = a.claimed_id.clone();
        }),
        ("two different identities", |a| {
            a.identity = a.identity.replace("7930", "7931");
        }),
        ("a nonce that is too old", |a| a.nonce = nonce_at(-400)),
        ("a nonce from the future", |a| a.nonce = nonce_at(400)),
        ("a nonce without a time", |a| {
            a.nonce = "whenever".to_owned()
        }),
        ("a signature that does not cover the identity", |a| {
            a.signed = "signed,op_endpoint,return_to,response_nonce,assoc_handle".to_owned();
        }),
    ];
    for (what, bend) in bends {
        let browser = Browser::new();
        let return_to = harness.begin(&browser, &request).await;
        let mut assertion = harness.steam().assertion(&return_to, victim);
        bend(&mut assertion);
        // Even if Steam would say yes to it.
        harness.steam().issue(&assertion);
        let (status, html) = visit(&harness, &browser, &assertion.callback()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}");
        assert!(html.contains(NOT_CONFIRMED), "{what}: {html}");
        assert_eq!(harness.steam().confirmations(), 0, "{what}");
        // And the sign-in is over.
        let genuine = harness.steam().assertion(&return_to, victim).callback();
        let (status, html) = visit(&harness, &browser, &genuine).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}");
        assert!(html.contains(EXPIRED), "{what}: {html}");
    }
    assert_eq!(harness.steam().confirmations(), 0);
}

#[tokio::test]
async fn an_assertion_belongs_to_one_sign_in() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;

    // An assertion Steam made for one sign-in, delivered to another: the
    // way to make somebody else's browser end up signed in as you, or to
    // reuse an assertion that was captured in transit.
    let first = Browser::new();
    let first_return = harness.begin(&first, &request).await;
    let second = Browser::new();
    let second_return = harness.begin(&second, &request).await;
    let assertion = harness.steam().assertion(&first_return, test_user());
    harness.steam().issue(&assertion);

    let (status, html) = visit(&harness, &second, &assertion.callback_at(&second_return)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(NOT_CONFIRMED), "{html}");
    assert_eq!(
        harness.steam().confirmations(),
        0,
        "refused before asking Steam"
    );

    // Where it belongs, it works, once.
    let response = first.get(&harness.local(&assertion.callback())).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let consent_url = location(&response);
    assert_eq!(harness.steam().confirmations(), 1);

    // Reloading the callback neither signs in again nor asks Steam again,
    // and does not disturb the sign-in that is under way.
    let (status, html) = visit(&harness, &first, &assertion.callback()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(EXPIRED), "{html}");
    assert_eq!(harness.steam().confirmations(), 1);
    let (status, html) = page(first.get(&harness.url(&consent_url)).await).await;
    assert_eq!(status, StatusCode::OK);
    let consent = ConsentPage::parse(html);
    assert_eq!(
        page(harness.decide(&first, &consent, "allow").await)
            .await
            .0,
        StatusCode::OK
    );

    // The same nonce in an assertion for a third sign-in, confirmed by
    // Steam or by something that answers for it: refused by this server's
    // own memory of the nonce.
    let third = Browser::new();
    let third_return = harness.begin(&third, &request).await;
    let mut replay = harness.steam().assertion(&third_return, test_user());
    replay.nonce = assertion.nonce.clone();
    harness.steam().issue(&replay);
    let (status, html) = visit(&harness, &third, &replay.callback()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        html.contains("This sign-in through Steam was already used."),
        "{html}"
    );
    assert_eq!(harness.steam().confirmations(), 2);
    // That sign-in is over as well.
    let genuine = harness.steam().sign_in(&third_return, test_user());
    assert_eq!(
        visit(&harness, &third, &genuine).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(harness.steam().confirmations(), 2);
}

#[tokio::test]
async fn cancelling_at_steam_returns_to_the_client_with_an_error() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await.with("state", "st&te=1");
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &request).await;
    let cancelled = format!(
        "{return_to}&openid.mode=cancel&openid.ns=http%3A%2F%2Fspecs.openid.net%2Fauth%2F2.0"
    );

    // Only for the browser that started it: otherwise anybody who learns
    // the link could end the sign-in, or use it as a redirector.
    let (status, _) = visit(&harness, &Browser::new(), &cancelled).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let response = browser.get(&harness.local(&cancelled)).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    assert_eq!(
        header_text(&response, "referrer-policy"),
        Some("no-referrer")
    );
    let target = location(&response);
    assert_eq!(base_of(&target), request.redirect_uri);
    let answer = query_of(&target);
    assert_eq!(answer["error"], "access_denied");
    assert_eq!(answer["state"], "st&te=1");
    assert_eq!(answer["iss"], harness.issuer);
    assert!(!answer.contains_key("code"));

    // The sign-in is over: signing in after all does nothing.
    let late = harness.steam().sign_in(&return_to, test_user());
    let (status, html) = visit(&harness, &browser, &late).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(EXPIRED), "{html}");
    assert_eq!(harness.steam().confirmations(), 0);
}

#[tokio::test]
async fn a_sign_in_has_ten_minutes() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;

    // Too slow at Steam.
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &request).await;
    harness.clock().advance(601);
    let callback = harness.steam().sign_in(&return_to, test_user());
    let (status, html) = visit(&harness, &browser, &callback).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(EXPIRED), "{html}");
    assert_eq!(harness.steam().confirmations(), 0);

    // Too slow on the consent page.
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    harness.clock().advance(601);
    let (status, html) = page(harness.decide(&browser, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains(EXPIRED), "{html}");
    assert!(!html.contains("smcp_ac_"));

    // Just in time.
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    harness.clock().advance(599);
    let (status, html) = page(harness.decide(&browser, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::OK);
    let code = query_of(&handoff(&html))["code"].clone();
    assert_eq!(
        harness.redeem(&request, &code).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_decision_counts_only_from_the_consent_page_it_was_shown_on() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    let decision_url = harness.url("/authorize/decision");

    // Another user's consent page has another token.
    let other = Browser::new();
    let other_consent = harness.reach_consent(&other, &request, other_user()).await;
    assert_ne!(consent.csrf, other_consent.csrf);

    // A page elsewhere that posts the form for the user (CSRF): it knows
    // or guesses the transaction, the browser adds the cookie, but the
    // token is missing or wrong.
    let forged_forms: [&[(&str, &str)]; 6] = [
        &[("tx", &consent.tx), ("decision", "allow")],
        &[("tx", &consent.tx), ("csrf", ""), ("decision", "allow")],
        &[
            ("tx", &consent.tx),
            ("csrf", "guess"),
            ("decision", "allow"),
        ],
        &[
            ("tx", &consent.tx),
            ("csrf", &other_consent.csrf),
            ("decision", "allow"),
        ],
        &[
            ("tx", &consent.tx),
            ("csrf", &consent.tx),
            ("decision", "allow"),
        ],
        &[
            ("tx", &consent.tx),
            ("csrf", &consent.csrf),
            ("csrf", &consent.csrf),
            ("decision", "allow"),
        ],
    ];
    for form in forged_forms {
        let (status, html) = page(browser.post_form(&decision_url, form).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{form:?}");
        assert!(html.contains(NOT_OUR_PAGE), "{html}");
        assert!(!html.contains("smcp_ac_"), "{html}");
    }

    // What browsers say about where a post comes from is believed when
    // it says "elsewhere", even with the right token.
    let good_form = [
        ("tx", consent.tx.as_str()),
        ("csrf", consent.csrf.as_str()),
        ("decision", "allow"),
    ];
    let elsewhere: [&[(&'static str, &str)]; 4] = [
        &[("origin", "https://evil.example")],
        &[("origin", "null"), ("sec-fetch-site", "cross-site")],
        &[("origin", "null"), ("sec-fetch-site", "same-site")],
        &[("sec-fetch-site", "cross-site")],
    ];
    for headers in elsewhere {
        let response = browser
            .post_form_with(&decision_url, &good_form, headers)
            .await;
        let (status, html) = page(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{headers:?}");
        assert!(html.contains(NOT_OUR_PAGE), "{html}");
    }

    // Not a form, or not a decision.
    // (What a cross-site script can send without a preflight.)
    let cookies: Vec<String> = browser
        .cookies()
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let response = harness
        .http
        .post(&decision_url)
        .header("cookie", cookies.join("; "))
        .header("content-type", "text/plain")
        .body(form_body(&good_form))
        .send()
        .await
        .expect("answer");
    assert_eq!(page(response).await.0, StatusCode::BAD_REQUEST);
    for decision in ["", "maybe", "ALLOW"] {
        let (status, html) = page(harness.decide(&browser, &consent, decision).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{decision:?}");
        assert!(!html.contains("smcp_ac_"), "{html}");
    }
    let response = browser
        .post_form(
            &decision_url,
            &[
                ("tx", &consent.tx),
                ("csrf", &consent.csrf),
                ("decision", "deny"),
                ("decision", "allow"),
            ],
        )
        .await;
    assert_eq!(page(response).await.0, StatusCode::BAD_REQUEST);

    // None of the attempts used the sign-in up or decided anything: the
    // user's own click still counts, from the browser's own origin too.
    let response = browser
        .post_form_with(
            &decision_url,
            &good_form,
            &[
                ("origin", &harness.issuer),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    let (status, html) = page(response).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let code = query_of(&handoff(&html))["code"].clone();
    assert_eq!(
        harness.redeem(&request, &code).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_decision_is_final() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;

    for first in ["allow", "deny"] {
        let browser = Browser::new();
        let return_to = harness.begin(&browser, &request).await;
        let callback = harness.steam().sign_in(&return_to, test_user());
        let response = browser.get(&harness.local(&callback)).await;
        let consent_url = location(&response);
        let (_, html) = page(browser.get(&harness.url(&consent_url)).await).await;
        let consent = ConsentPage::parse(html);
        let cookie = browser.cookies();

        let (status, html) = page(harness.decide(&browser, &consent, first).await).await;
        assert_eq!(status, StatusCode::OK);
        let answer = query_of(&handoff(&html));
        assert_eq!(answer.contains_key("code"), first == "allow");
        assert_eq!(answer.contains_key("error"), first == "deny");
        assert!(browser.cookies().is_empty(), "the cookie is cleared");

        // Even a browser that kept the cookie gets nowhere with the
        // transaction afterwards: not a second code, not a changed mind.
        for (name, value) in &cookie {
            browser.set_cookie(name, value);
        }
        for second in ["allow", "deny"] {
            let (status, html) = page(harness.decide(&browser, &consent, second).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{first} then {second}");
            assert!(html.contains(EXPIRED), "{html}");
            assert!(!html.contains("smcp_ac_"), "{html}");
        }
        let (status, _) = page(browser.get(&harness.url(&consent_url)).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = visit(&harness, &browser, &callback).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let again = harness.steam().sign_in(&return_to, test_user());
        let (status, _) = visit(&harness, &browser, &again).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(harness.steam().confirmations(), 2, "one per sign-in");
}

#[tokio::test]
async fn the_consent_page_exists_only_after_a_sign_in() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &request).await;
    let tx = query_of(&return_to)["tx"].clone();

    // Skipping Steam.
    let (status, html) = page(
        browser
            .get(&harness.url(&format!("/authorize/consent?tx={tx}")))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        html.contains("Nobody has signed in through Steam"),
        "{html}"
    );
    assert!(!html.contains("name=\"csrf\""), "{html}");
    // A decision without a consent page has no token to show.
    let response = browser
        .post_form(
            &harness.url("/authorize/decision"),
            &[("tx", &tx), ("csrf", &tx), ("decision", "allow")],
        )
        .await;
    assert_eq!(page(response).await.0, StatusCode::FORBIDDEN);

    // Transactions that do not exist, in any spelling.
    let long = "A".repeat(4_000);
    for tx in ["", "nope", "../../etc/passwd", "%00", &long, "tx=a&tx=b"] {
        for path in ["/authorize/consent", "/auth/steam/callback"] {
            let url = harness.url(&format!("{path}?tx={tx}"));
            let (status, html) = page(browser.get(&url).await).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {tx:.20}");
            assert!(html.contains(EXPIRED), "{html}");
        }
    }
    let (status, _) = page(browser.get(&harness.url("/authorize/consent")).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The sign-in itself is untouched by all of that.
    let callback = harness.steam().sign_in(&return_to, test_user());
    let response = browser.get(&harness.local(&callback)).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}
