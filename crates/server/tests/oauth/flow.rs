//! Discovery and the happy paths.

use reqwest::StatusCode;
use serde_json::{Value, json};
use steam_mcp_core::testing::{other_user, test_user};

use crate::support::{
    AuthRequest, Browser, Harness, Setup, Tokens, WEB_REDIRECT, attribute, base_of, challenge,
    handoff, header_text, json_body, location, page, query_of, third_user,
};

#[tokio::test]
async fn a_client_finds_its_way_from_a_bare_401_to_a_tool_call() {
    let harness = Harness::start(&["--oauth-public"]).await;
    harness.steam().set_persona(test_user(), "gabe");
    let issuer = harness.issuer.clone();

    // 1. No token: the challenge says where to start.
    let refused = harness.mcp(None, "tools/list", json!({})).await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let wanted = challenge(&refused);
    assert_eq!(
        wanted,
        format!(
            "Bearer resource_metadata=\"{issuer}/.well-known/oauth-protected-resource/mcp\", \
             scope=\"steam\""
        ),
        "no error code when no token was sent (RFC 6750)"
    );
    let metadata_url = attribute(&wanted, "resource_metadata=\"");

    // 2. Protected resource metadata (RFC 9728).
    let response = harness
        .http
        .get(&metadata_url)
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_text(&response, "access-control-allow-origin"),
        Some("*")
    );
    let resource = json_body(response).await;
    assert_eq!(
        resource["resource"],
        format!("{issuer}/mcp"),
        "exactly the URL a user enters in a client"
    );
    assert_eq!(resource["authorization_servers"], json!([issuer]));
    assert_eq!(resource["scopes_supported"], json!(["steam"]));
    assert_eq!(resource["bearer_methods_supported"], json!(["header"]));
    // The same document without the path suffix.
    let root = json_body(harness.get("/.well-known/oauth-protected-resource").await).await;
    assert_eq!(root, resource);

    // 3. Authorization server metadata (RFC 8414), under both names.
    let authorization_server = resource["authorization_servers"][0]
        .as_str()
        .expect("issuer");
    let response = harness
        .http
        .get(format!(
            "{authorization_server}/.well-known/oauth-authorization-server"
        ))
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status(), StatusCode::OK);
    let server = json_body(response).await;
    assert_eq!(server["issuer"], issuer);
    assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(server["response_types_supported"], json!(["code"]));
    assert_eq!(
        server["grant_types_supported"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(
        server["token_endpoint_auth_methods_supported"],
        json!(["none"])
    );
    assert_eq!(server["client_id_metadata_document_supported"], true);
    assert_eq!(
        server["authorization_response_iss_parameter_supported"],
        true
    );
    let openid = json_body(harness.get("/.well-known/openid-configuration").await).await;
    assert_eq!(openid, server);
    let endpoint = |name: &str| server[name].as_str().expect("an endpoint").to_owned();
    assert_eq!(
        endpoint("authorization_endpoint"),
        format!("{issuer}/authorize")
    );
    assert_eq!(endpoint("token_endpoint"), format!("{issuer}/token"));
    assert_eq!(endpoint("revocation_endpoint"), format!("{issuer}/revoke"));

    // 4. Dynamic client registration (RFC 7591).
    let response = harness
        .http
        .post(endpoint("registration_endpoint"))
        .json(&json!({
            "client_name": "Example Client",
            "redirect_uris": [WEB_REDIRECT],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    let registered = json_body(response).await;
    assert_eq!(registered["token_endpoint_auth_method"], "none");
    assert_eq!(registered["redirect_uris"], json!([WEB_REDIRECT]));
    assert!(
        registered.get("client_secret").is_none(),
        "public clients only"
    );
    let client_id = registered["client_id"].as_str().expect("client id");

    // 5. The user's browser: Steam, then consent.
    let request = AuthRequest::new(&harness, client_id, WEB_REDIRECT);
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    for shown in [
        "gabe <span class=\"note\">(SteamID 76561197960287930)</span>",
        "An application calling itself &quot;Example Client&quot; <span class=\"note\">\
         (unverified)</span>",
        "<p class=\"where\">claude.ai</p>",
        "<title>Sign in through Steam</title>",
        "read your Steam library",
    ] {
        assert!(consent.html.contains(shown), "{shown}:\n{}", consent.html);
    }
    assert!(!consent.html.to_ascii_lowercase().contains("<script"));
    let (status, html) = page(harness.decide(&browser, &consent, "allow").await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        browser.cookies().is_empty(),
        "the sign-in cookie is cleared once it has done its job"
    );
    let target = handoff(&html);
    assert_eq!(base_of(&target), WEB_REDIRECT);
    let answer = query_of(&target);
    assert_eq!(answer["state"], "state-1");
    assert_eq!(answer["iss"], issuer);
    let code = &answer["code"];
    assert!(code.starts_with("smcp_ac_") && code.len() == 51, "{code}");

    // 6. The token.
    let response = harness.redeem(&request, code).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    assert_eq!(
        header_text(&response, "access-control-allow-origin"),
        Some("*")
    );
    let body = json_body(response).await;
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["expires_in"], 3600);
    assert_eq!(body["scope"], "steam");
    let tokens = Tokens::parse(&body);
    assert!(tokens.access.starts_with("smcp_at_") && tokens.access.len() == 51);
    assert!(tokens.refresh.starts_with("smcp_rt_") && tokens.refresh.len() == 51);

    // 7. And the tool call it was all for.
    let listing = harness
        .mcp(Some(&tokens.access), "tools/list", json!({}))
        .await;
    assert_eq!(listing.status(), StatusCode::OK);
    assert_eq!(
        json_body(listing).await["result"]["tools"]
            .as_array()
            .map(Vec::len),
        Some(15)
    );
    let saved = harness
        .call_tool(
            &tokens.access,
            "save_memory",
            json!({ "text": "I never play horror games" }),
        )
        .await;
    assert!(saved.contains("horror"), "{saved}");
    let listed = harness
        .call_tool(&tokens.access, "list_memories", json!({}))
        .await;
    assert!(listed.contains("I never play horror games"), "{listed}");
}

#[tokio::test]
async fn two_users_never_see_each_others_data() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let (_, alice) = harness.sign_in(test_user()).await;
    let (_, bob) = harness.sign_in(other_user()).await;
    assert_ne!(alice.access, bob.access);

    harness
        .call_tool(
            &alice.access,
            "save_memory",
            json!({ "text": "Alice loves city builders" }),
        )
        .await;
    harness
        .call_tool(
            &bob.access,
            "save_memory",
            json!({ "text": "Bob only plays roguelikes" }),
        )
        .await;

    let alices = harness
        .call_tool(&alice.access, "list_memories", json!({}))
        .await;
    assert!(alices.contains("Alice loves city builders"), "{alices}");
    assert!(!alices.contains("Bob"), "{alices}");
    let bobs = harness
        .call_tool(&bob.access, "list_memories", json!({}))
        .await;
    assert!(bobs.contains("Bob only plays roguelikes"), "{bobs}");
    assert!(!bobs.contains("Alice"), "{bobs}");

    // Wiping one account leaves the other alone.
    harness
        .call_tool(
            &alice.access,
            "delete_all_memories",
            json!({ "confirm": "delete all my memories" }),
        )
        .await;
    let bobs = harness
        .call_tool(&bob.access, "list_memories", json!({}))
        .await;
    assert!(bobs.contains("Bob only plays roguelikes"), "{bobs}");
}

#[tokio::test]
async fn a_private_server_serves_its_allow_list_and_nobody_else() {
    let allowed = format!("{},{}", test_user(), other_user());
    let harness = Harness::start(&["--allowed-steam-id", &allowed]).await;

    // Both listed accounts get in, each to their own data.
    let (_, first) = harness.sign_in(test_user()).await;
    let (_, second) = harness.sign_in(other_user()).await;
    harness
        .call_tool(
            &first.access,
            "save_memory",
            json!({ "text": "listed and welcome" }),
        )
        .await;
    let other = harness
        .call_tool(&second.access, "list_memories", json!({}))
        .await;
    assert!(!other.contains("listed and welcome"), "{other}");

    // A stranger signs in at Steam successfully, and is turned away here.
    let request = harness.web_client().await.with("state", "stranger-state");
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &request).await;
    let callback = harness.steam().sign_in(&return_to, third_user());
    let (status, html) = page(browser.get(&harness.local(&callback)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains("<h1>This server is private</h1>"), "{html}");
    assert!(html.contains(&third_user().to_string()), "{html}");
    // The way back tells the client, and carries no code.
    let back = attribute(&html, "<a class=\"button\" href=\"");
    assert_eq!(base_of(&back), WEB_REDIRECT);
    let answer = query_of(&back);
    assert_eq!(answer["error"], "access_denied");
    assert_eq!(answer["state"], "stranger-state");
    assert_eq!(answer["iss"], harness.issuer);
    assert!(!answer.contains_key("code"));
    // The transaction is spent: there is no consent page to go to.
    let tx = &query_of(&return_to)["tx"];
    let (status, _) = page(
        browser
            .get(&harness.url(&format!("/authorize/consent?tx={tx}")))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn steam_id_alone_makes_a_server_for_its_owner() {
    let owner = test_user().to_string();
    let harness = Harness::start(&["--steam-id", &owner]).await;
    let (_, tokens) = harness.sign_in(test_user()).await;
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);

    let request = harness.web_client().await;
    let browser = Browser::new();
    let return_to = harness.begin(&browser, &request).await;
    let callback = harness.steam().sign_in(&return_to, other_user());
    let (status, _) = page(browser.get(&harness.local(&callback)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The configured account is on the list; it is never a default
    // identity. Without a token there is no user at all.
    let anonymous = harness
        .mcp(None, "tools/call", json!({ "name": "list_memories" }))
        .await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_client_can_identify_itself_with_a_metadata_document() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let client_id = "https://client.example/oauth/client.json";
    harness.world.documents.publish(
        client_id,
        &json!({
            "client_id": client_id,
            "client_name": "Example Desktop",
            "redirect_uris": ["http://127.0.0.1:3000/callback", "https://client.example/callback"],
            "token_endpoint_auth_method": "none"
        }),
    );
    let request = AuthRequest::new(&harness, client_id, "https://client.example/callback");
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    // The name is still the client's word, but the host it is published
    // at was established by fetching it, and that is what identifies it.
    assert!(
        consent.html.contains(
            "The application published at <strong>client.example</strong> <span \
             class=\"note\">(it calls itself &quot;Example Desktop&quot;)</span>"
        ),
        "{}",
        consent.html
    );
    assert!(!consent.html.contains("unverified"));
    let (_, html) = page(harness.decide(&browser, &consent, "allow").await).await;
    let code = query_of(&handoff(&html))["code"].clone();
    let response = harness.redeem(&request, &code).await;
    assert_eq!(response.status(), StatusCode::OK);
    let tokens = Tokens::parse(&json_body(response).await);
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);

    // Refreshing does not need the document again, and neither does a
    // second sign-in while the first fetch is remembered.
    let refreshed = harness.refresh(client_id, &tokens.refresh).await;
    assert_eq!(refreshed.status(), StatusCode::OK);
    harness.tokens_for(&request, test_user()).await;
    assert_eq!(harness.world.documents.fetches(), 1);

    // A loopback redirect from the same document, on whatever port the
    // client happens to listen.
    let native = AuthRequest::new(&harness, client_id, "http://127.0.0.1:49152/callback");
    let consent = harness
        .reach_consent(&Browser::new(), &native, test_user())
        .await;
    assert!(
        consent
            .html
            .contains("<p class=\"where\">127.0.0.1:49152</p>")
    );
    assert!(
        consent.html.contains("a program on this computer"),
        "{}",
        consent.html
    );
}

#[tokio::test]
async fn metadata_documents_that_cannot_be_trusted_stop_the_sign_in() {
    use mcp_server_steam::http::oauth::cimd::FetchError;

    let harness = Harness::start(&["--oauth-public"]).await;
    let documents = &harness.world.documents;
    let redirect = "https://client.example/callback";
    let document = |client_id: &str| json!({ "client_id": client_id, "redirect_uris": [redirect] });

    // A document that claims to be another client.
    let impostor = "https://impostor.example/client.json";
    documents.publish(
        impostor,
        &document("https://client.example/oauth/client.json"),
    );
    // A host the guard refuses to talk to, and one that is not there.
    let internal = "https://intranet.example/client.json";
    documents.fail(internal, FetchError::AddressNotPublic);
    let missing = "https://missing.example/client.json";
    // A document that asks for client authentication this server lacks.
    let confidential = "https://confidential.example/client.json";
    let mut with_secret = document(confidential);
    with_secret["token_endpoint_auth_method"] = json!("client_secret_basic");
    documents.publish(confidential, &with_secret);
    // URLs that are not acceptable client ids are never fetched.
    let never_fetched = [
        "https://127.0.0.1/client.json",
        "https://client.example:8443/client.json",
        "https://client.example",
        "https://user:pw@client.example/client.json",
        "https://client.example/client.json#fragment",
        "https://localhost/client.json",
    ];

    let fetched_before = documents.fetches();
    for client_id in [impostor, internal, missing, confidential] {
        let request = AuthRequest::new(&harness, client_id, redirect);
        let (status, html) = page(harness.authorize(&Browser::new(), &request).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{client_id}");
        assert!(
            html.contains("metadata document could not be used"),
            "{html}"
        );
    }
    assert_eq!(documents.fetches(), fetched_before + 4);
    for client_id in never_fetched {
        let request = AuthRequest::new(&harness, client_id, redirect);
        let (status, _) = page(harness.authorize(&Browser::new(), &request).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{client_id}");
    }
    assert_eq!(
        documents.fetches(),
        fetched_before + 4,
        "nothing more was fetched"
    );

    // A redirect URI the document does not list is refused like any other.
    let listed = "https://listed.example/client.json";
    documents.publish(listed, &document(listed));
    let request = AuthRequest::new(&harness, listed, "https://evil.example/callback");
    let (status, _) = page(harness.authorize(&Browser::new(), &request).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn native_clients_may_listen_on_any_loopback_port_but_nowhere_else() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let client_id = harness
        .register(
            "Claude Code",
            &[
                "http://localhost:51234/callback",
                "http://127.0.0.1:51234/callback",
            ],
        )
        .await;

    // The port is chosen at run time (RFC 8252, section 7.3).
    for redirect in [
        "http://localhost:51234/callback",
        "http://localhost:60001/callback",
        "http://127.0.0.1:8/callback",
        "http://localhost/callback",
    ] {
        let request = AuthRequest::new(&harness, client_id.as_str(), redirect);
        let tokens = harness.tokens_for(&request, test_user()).await;
        assert_eq!(
            harness.status_with(&tokens.access).await,
            StatusCode::OK,
            "{redirect}"
        );
    }

    // Everything else about the URI is compared exactly.
    for redirect in [
        "http://localhost:51234/other",
        "http://localhost:51234/callback/",
        "http://localhost:51234/callback?x=1",
        "http://localhost:51234/",
        "https://localhost:51234/callback",
        "http://[::1]:51234/callback",
        "http://localhost.evil.example:51234/callback",
        "http://192.168.1.10:51234/callback",
        "http://127.0.0.2:51234/callback",
    ] {
        let request = AuthRequest::new(&harness, client_id.as_str(), redirect);
        let response = harness.authorize(&Browser::new(), &request).await;
        let (status, html) = page(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{redirect}");
        assert!(html.contains("not one it registered"), "{html}");
    }
}

#[tokio::test]
async fn behind_tls_everything_is_named_by_the_public_url() {
    // The server speaks plain HTTP; the public URL is what the proxy in
    // front of it is reached by.
    let public = "https://steam.example.com";
    let harness = Harness::start_with(Setup {
        public_url: Some(public.to_owned()),
        ..Setup::args(&["--oauth-public"])
    })
    .await;

    let refused = harness.mcp(None, "tools/list", json!({})).await;
    assert!(
        challenge(&refused).contains(
            "resource_metadata=\"https://steam.example.com/.well-known/oauth-protected-resource/mcp\""
        ),
        "{}",
        challenge(&refused)
    );
    let resource = json_body(
        harness
            .get("/.well-known/oauth-protected-resource/mcp")
            .await,
    )
    .await;
    assert_eq!(resource["resource"], "https://steam.example.com/mcp");
    assert_eq!(
        resource["authorization_servers"],
        json!(["https://steam.example.com"])
    );
    let server = json_body(harness.get("/.well-known/oauth-authorization-server").await).await;
    for (name, value) in server.as_object().expect("object") {
        if let Value::String(url) = value {
            assert!(url.starts_with(public), "{name}: {url}");
        }
    }

    // Over https the sign-in cookie cannot be set by anything but this
    // exact origin, and never travels in the clear.
    let request = harness.web_client().await;
    let response = harness.authorize(&Browser::new(), &request).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = header_text(&response, "set-cookie")
        .expect("a cookie")
        .to_owned();
    let steam = query_of(&location(&response));
    // Each sign-in has a cookie of its own, named after its transaction.
    let transaction = query_of(&steam["openid.return_to"])["tx"].clone();
    assert!(
        cookie.starts_with(&format!("__Host-steam-mcp-signin-{}=", &transaction[..16])),
        "{cookie}"
    );
    for attribute in [
        "; Path=/",
        "; Max-Age=600",
        "; HttpOnly",
        "; SameSite=Lax",
        "; Secure",
    ] {
        assert!(cookie.contains(attribute), "{attribute}: {cookie}");
    }
    assert!(!cookie.contains("Domain"), "{cookie}");
    assert_eq!(steam["openid.realm"], "https://steam.example.com/");
    assert!(
        steam["openid.return_to"].starts_with("https://steam.example.com/auth/steam/callback?tx="),
        "{}",
        steam["openid.return_to"]
    );

    // The whole flow works through the "proxy".
    let tokens = harness.tokens_for(&request, test_user()).await;
    assert_eq!(harness.status_with(&tokens.access).await, StatusCode::OK);
}

#[tokio::test]
async fn on_loopback_the_cookie_works_without_tls() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let request = harness.web_client().await;
    let response = harness.authorize(&Browser::new(), &request).await;
    let cookie = header_text(&response, "set-cookie")
        .expect("a cookie")
        .to_owned();
    assert!(cookie.starts_with("steam-mcp-signin-"), "{cookie}");
    for attribute in ["; Path=/", "; HttpOnly", "; SameSite=Lax"] {
        assert!(cookie.contains(attribute), "{attribute}: {cookie}");
    }
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert_eq!(header_text(&response, "cache-control"), Some("no-store"));
    assert_eq!(
        header_text(&response, "referrer-policy"),
        Some("no-referrer")
    );
}

#[tokio::test]
async fn scripts_elsewhere_may_read_metadata_and_tokens_but_not_pages() {
    let harness = Harness::start(&["--oauth-public"]).await;
    let origin = "https://app.example";

    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
        "/token",
        "/register",
        "/revoke",
    ] {
        let preflight = harness
            .http
            .request(reqwest::Method::OPTIONS, harness.url(path))
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .send()
            .await
            .expect("answer");
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT, "{path}");
        assert_eq!(
            header_text(&preflight, "access-control-allow-origin"),
            Some("*"),
            "{path}"
        );
        assert!(
            header_text(&preflight, "access-control-allow-methods").is_some(),
            "{path}"
        );
        assert!(
            header_text(&preflight, "access-control-allow-credentials").is_none(),
            "{path}: no cookies are involved"
        );
    }
    // Errors are readable too, or a script could not tell what went wrong.
    let response = harness
        .http
        .post(harness.url("/token"))
        .header("origin", origin)
        .header("content-type", "application/x-www-form-urlencoded")
        .body("grant_type=authorization_code")
        .send()
        .await
        .expect("answer");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        header_text(&response, "access-control-allow-origin"),
        Some("*")
    );

    // The pages a signed-in user sees are nobody else's to read, and a
    // preflight for them is not answered.
    let request = harness.web_client().await;
    let browser = Browser::new();
    let consent = harness.reach_consent(&browser, &request, test_user()).await;
    for path in [
        "/authorize".to_owned(),
        "/auth/steam/callback".to_owned(),
        format!("/authorize/consent?tx={}", consent.tx),
        "/authorize/decision".to_owned(),
    ] {
        let preflight = harness
            .http
            .request(reqwest::Method::OPTIONS, harness.url(&path))
            .header("origin", origin)
            .header("access-control-request-method", "POST")
            .send()
            .await
            .expect("answer");
        assert_ne!(preflight.status(), StatusCode::NO_CONTENT, "{path}");
        assert!(
            header_text(&preflight, "access-control-allow-origin").is_none(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_database_survives_a_restart() {
    let first = Harness::start(&["--oauth-public"]).await;
    let (request, tokens) = first.sign_in(test_user()).await;
    first
        .call_tool(
            &tokens.access,
            "save_memory",
            json!({ "text": "kept across restarts" }),
        )
        .await;
    let issuer = first.issuer.clone();
    let world = first.stop().await;

    // The same data directory, the same public URL, a new process.
    let second = Harness::start_with(Setup {
        public_url: Some(issuer),
        world: Some(world),
        ..Setup::args(&["--oauth-public"])
    })
    .await;
    let listed = second
        .call_tool(&tokens.access, "list_memories", json!({}))
        .await;
    assert!(listed.contains("kept across restarts"), "{listed}");
    let refreshed = second.refresh(&request.client_id, &tokens.refresh).await;
    assert_eq!(refreshed.status(), StatusCode::OK);
}
