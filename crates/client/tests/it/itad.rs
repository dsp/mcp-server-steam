//! `IsThereAnyDeal` against hand-built shapes (see the fixture README).

use serde_json::json;
use steam_mcp_client::{ApiKey, IsThereAnyDeal};
use steam_mcp_core::ports::PriceHistoryProvider;
use steam_mcp_core::{AppId, Error};
use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{self, ITAD_KEY, ok, region};

const LOOKUP: &str = "/lookup/id/shop/61/v1";
const OVERVIEW: &str = "/games/overview/v2";
const GAME: &str = "018d937f-21e1-728e-86d7-9acb3c59f2bb";
const CYBERPUNK: AppId = AppId(1_091_500);

fn client(server: &MockServer) -> IsThereAnyDeal {
    IsThereAnyDeal::new(
        support::upstream(server, "IsThereAnyDeal"),
        ApiKey::new(ITAD_KEY).expect("key"),
    )
}

async fn mount_lookup(server: &MockServer, id: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path(LOOKUP))
        .and(query_param("key", ITAD_KEY))
        .and(body_json(json!(["app/1091500"])))
        .respond_with(support::json(200, json!({"app/1091500": id})))
        .mount(server)
        .await;
}

async fn mount_overviews(server: &MockServer, steam: ResponseTemplate, all: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(OVERVIEW))
        .and(query_param("shops", "61"))
        .and(query_param("country", "US"))
        .and(body_json(json!([GAME])))
        .respond_with(steam)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(OVERVIEW))
        .and(query_param_is_missing("shops"))
        .and(query_param("country", "US"))
        .and(body_json(json!([GAME])))
        .respond_with(all)
        .mount(server)
        .await;
}

#[tokio::test]
async fn history_combines_the_steam_only_and_the_all_shops_overview() {
    let server = MockServer::start().await;
    mount_lookup(&server, json!(GAME)).await;
    mount_overviews(
        &server,
        ok("synthetic/itad_overview_steam.json"),
        ok("synthetic/itad_overview_all_shops.json"),
    )
    .await;

    let history = client(&server)
        .price_history(CYBERPUNK, &region("us", "english"))
        .await
        .expect("history")
        .expect("tracked");

    let steam_low = history.steam_low.expect("steam low");
    assert_eq!(steam_low.shop, "Steam");
    assert_eq!(
        (steam_low.cents, steam_low.currency.as_str()),
        (1799, "USD")
    );
    assert_eq!(steam_low.discount_percent, 70);
    // 2026-06-26T19:00:21+02:00
    assert_eq!(steam_low.at, Some(1_782_493_221));

    let all_time = history.all_time_low.expect("all-time low");
    assert_eq!(all_time.shop, "Epic Game Store");
    assert_eq!(all_time.cents, 1499);
    assert_eq!(all_time.discount_percent, 75);

    // GOG at 16.19 beats Steam's current 17.99.
    let elsewhere = history.best_current_elsewhere.expect("cheaper elsewhere");
    assert_eq!(elsewhere.shop, "GOG");
    assert_eq!(elsewhere.cents, 1619);
}

#[tokio::test]
async fn steam_being_the_best_price_means_nothing_cheaper_elsewhere() {
    let server = MockServer::start().await;
    mount_lookup(&server, json!(GAME)).await;
    // Both views name Steam as the best current deal.
    mount_overviews(
        &server,
        ok("synthetic/itad_overview_steam.json"),
        ok("synthetic/itad_overview_steam.json"),
    )
    .await;

    let history = client(&server)
        .price_history(CYBERPUNK, &region("US", "english"))
        .await
        .expect("history")
        .expect("tracked");
    assert_eq!(history.best_current_elsewhere, None);
    assert!(history.steam_low.is_some() && history.all_time_low.is_some());
}

#[tokio::test]
async fn a_tie_or_a_different_currency_is_not_cheaper_elsewhere() {
    for (cents, currency) in [(1799, "USD"), (100, "EUR")] {
        let server = MockServer::start().await;
        mount_lookup(&server, json!(GAME)).await;
        let other_shop = json!({"prices": [{"id": GAME, "current": {
            "shop": {"id": 35, "name": "GOG"},
            "price": {"amount": 0.0, "amountInt": cents, "currency": currency},
            "cut": 0
        }}]});
        mount_overviews(
            &server,
            ok("synthetic/itad_overview_steam.json"),
            support::json(200, other_shop),
        )
        .await;

        let history = client(&server)
            .price_history(CYBERPUNK, &region("US", "english"))
            .await
            .expect("history")
            .expect("tracked");
        assert_eq!(history.best_current_elsewhere, None, "{cents} {currency}");
        assert_eq!(history.all_time_low, None);
    }
}

#[tokio::test]
async fn an_app_the_tracker_does_not_know_has_no_history() {
    for answer in [
        json!({"app/1091500": null}),
        json!({}),
        json!({"app/1091500": 5}),
    ] {
        let server = MockServer::start().await;
        Mock::given(path(LOOKUP))
            .respond_with(support::json(200, answer))
            .mount(&server)
            .await;
        let history = client(&server)
            .price_history(CYBERPUNK, &region("US", "english"))
            .await
            .expect("answered");
        assert_eq!(history, None);
        // No point asking for prices of a game without an id.
        assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
    }
}

#[tokio::test]
async fn a_tracked_game_without_price_records_is_known_but_empty() {
    let server = MockServer::start().await;
    mount_lookup(&server, json!(GAME)).await;
    let nothing = support::json(200, json!({"prices": [], "bundles": []}));
    mount_overviews(&server, nothing.clone(), nothing).await;

    let history = client(&server)
        .price_history(CYBERPUNK, &region("US", "english"))
        .await
        .expect("history")
        .expect("tracked");
    assert_eq!(history, Default::default());
}

#[tokio::test]
async fn odd_price_shapes_are_dropped_not_fatal() {
    let server = MockServer::start().await;
    mount_lookup(&server, json!(GAME)).await;
    let odd = json!({"prices": [
        {"id": "someone-else", "lowest": {"shop": {"id": 61, "name": "Steam"},
            "price": {"amountInt": 1, "currency": "USD"}}},
        {"id": GAME,
         "current": "n/a",
         "lowest": {"shop": {"id": "61", "name": "Steam"},
            "price": {"amount": 4.99, "amountInt": "499", "currency": "USD"},
            "cut": 250, "timestamp": "last tuesday"}}
    ]});
    mount_overviews(
        &server,
        support::json(200, odd.clone()),
        support::json(200, odd),
    )
    .await;

    let history = client(&server)
        .price_history(CYBERPUNK, &region("US", "english"))
        .await
        .expect("history")
        .expect("tracked");
    let low = history.steam_low.expect("low");
    assert_eq!(low.cents, 499, "the entry for another game is ignored");
    assert_eq!(low.discount_percent, 100);
    assert_eq!(low.at, None);
    assert_eq!(history.best_current_elsewhere, None);
}

#[tokio::test]
async fn a_rejected_key_is_unauthorized_and_stays_secret() {
    let server = MockServer::start().await;
    Mock::given(path(LOOKUP))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_string(format!("{{\"reason\":\"invalid key {ITAD_KEY}\"}}")),
        )
        .mount(&server)
        .await;

    let err = client(&server)
        .price_history(CYBERPUNK, &region("US", "english"))
        .await
        .expect_err("denied");
    assert!(matches!(err, Error::Unauthorized(_)), "{err:?}");
    assert!(!format!("{err} {err:?}").contains(ITAD_KEY));
}

#[tokio::test]
async fn failures_never_show_the_key_from_the_query_string() {
    let server = MockServer::start().await;
    mount_lookup(&server, json!(GAME)).await;
    Mock::given(path(OVERVIEW))
        .respond_with(
            ResponseTemplate::new(500).set_body_string(format!("error for ?key={ITAD_KEY}")),
        )
        .mount(&server)
        .await;

    let err = client(&server)
        .price_history(CYBERPUNK, &region("US", "english"))
        .await
        .expect_err("server error");
    assert!(err.is_transient());
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(ITAD_KEY), "{shown}");
    assert!(shown.contains("/games/overview/v2"), "{shown}");
}

#[tokio::test]
async fn throttling_with_a_long_retry_after_is_reported_with_the_wait() {
    let server = MockServer::start().await;
    Mock::given(path(LOOKUP))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "240"))
        .expect(1)
        .mount(&server)
        .await;

    let err = client(&server)
        .price_history(CYBERPUNK, &region("US", "english"))
        .await
        .expect_err("throttled");
    match err {
        Error::RateLimited {
            service,
            retry_after,
        } => {
            assert_eq!(service, "IsThereAnyDeal");
            assert_eq!(retry_after, Some(std::time::Duration::from_secs(240)));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}
