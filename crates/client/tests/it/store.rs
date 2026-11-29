//! `SteamStore`: synthetic `GetItems` shapes, real captures of the store
//! host's endpoints.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use steam_mcp_client::SteamStore;
use steam_mcp_core::model::{AppKind, DeckCompat, Region, StoreApp};
use steam_mcp_core::ports::Catalog;
use steam_mcp_core::testing::{FixedClock, InMemoryCache};
use steam_mcp_core::{AppId, Error};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::support::{self, STEAM_KEY, ok, query, region, requests_to};

const GET_ITEMS: &str = "/IStoreBrowseService/GetItems/v1/";
const TAG_LIST: &str = "/IStoreService/GetTagList/v1/";
const MOST_PLAYED: &str = "/ISteamChartsService/GetMostPlayedGames/v1/";
const APPDETAILS: &str = "/api/appdetails";
const POPULAR_TAGS: &str = "/tagdata/populartags/english";
const SEARCH: &str = "/api/storesearch/";
const FEATURED: &str = "/api/featuredcategories";

const CYBERPUNK: AppId = AppId(1_091_500);
const TF2: AppId = AppId(440);
const PORTAL_2: AppId = AppId(620);

/// The two hosts as separate mock servers, so a request sent to the wrong
/// host fails the test instead of happening to work.
struct Hosts {
    api: MockServer,
    store: MockServer,
}

impl Hosts {
    async fn start() -> Self {
        Hosts {
            api: MockServer::start().await,
            store: MockServer::start().await,
        }
    }

    fn client(&self) -> SteamStore {
        self.client_with_key(Some(support::steam_key()))
    }

    fn client_with_key(&self, key: Option<steam_mcp_client::ApiKey>) -> SteamStore {
        SteamStore::new(
            support::upstream(&self.api, "Steam Web API"),
            support::upstream(&self.store, "Steam store"),
            key,
        )
    }

    async fn api(&self, route: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(response)
            .mount(&self.api)
            .await;
    }

    async fn store(&self, route: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(response)
            .mount(&self.store)
            .await;
    }

    /// The per-app endpoint answering one app with a full store page.
    async fn store_page(&self, app: AppId, fixture: &str) {
        Mock::given(path(APPDETAILS))
            .and(query_param("appids", app.to_string()))
            .respond_with(ok(fixture))
            .mount(&self.store)
            .await;
    }

    /// The price-only lookup used to learn a country's currency.
    async fn currency_probe(&self, response: ResponseTemplate) {
        Mock::given(path(APPDETAILS))
            .and(query_param("filters", "price_overview"))
            .respond_with(response)
            .mount(&self.store)
            .await;
    }

    async fn store_page_requests(&self) -> Vec<Request> {
        requests_to(&self.store, APPDETAILS)
            .await
            .into_iter()
            .filter(|request| query(request, "filters").as_deref() != Some("price_overview"))
            .collect()
    }
}

fn us() -> Region {
    region("US", "english")
}

fn by_id(apps: &[StoreApp], id: AppId) -> &StoreApp {
    apps.iter()
        .find(|app| app.app_id == id)
        .unwrap_or_else(|| panic!("app {id} is missing from the result"))
}

fn asked_ids(request: &Request) -> Vec<u32> {
    let input: serde_json::Value =
        serde_json::from_str(&query(request, "input_json").expect("input_json")).expect("json");
    input["ids"]
        .as_array()
        .expect("ids")
        .iter()
        .map(|id| id["appid"].as_u64().expect("appid") as u32)
        .collect()
}

/// Answers `GetItems` with a minimal, free store page for every id asked.
struct EveryAppExists;

impl Respond for EveryAppExists {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let items: Vec<_> = asked_ids(request)
            .into_iter()
            .map(|id| json!({"appid": id, "success": 1, "name": format!("Game {id}"), "is_free": true}))
            .collect();
        support::json(200, json!({"response": {"store_items": items}}))
    }
}

#[tokio::test]
async fn one_batched_call_yields_price_reviews_tags_and_deck_status() {
    let hosts = Hosts::start().await;
    Mock::given(method("GET"))
        .and(path(GET_ITEMS))
        .and(header("x-webapi-key", STEAM_KEY))
        .respond_with(ok("synthetic/get_items_1091500.json"))
        .expect(1)
        .mount(&hosts.api)
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    hosts
        .currency_probe(ok("appdetails_multi_price_overview.json"))
        .await;

    let apps = hosts
        .client()
        .apps(&[CYBERPUNK], &us())
        .await
        .expect("apps");
    assert_eq!(apps.len(), 1);
    let app = &apps[0];

    assert_eq!(app.app_id, CYBERPUNK);
    assert_eq!(app.name, "Cyberpunk 2077");
    assert_eq!(app.kind, AppKind::Game);
    assert!(!app.is_free);

    // Prices arrive as strings of minor units; the currency is learned
    // from the store because GetItems does not state it.
    let price = app.price.as_ref().expect("price");
    assert_eq!(price.currency, "USD");
    assert_eq!((price.initial_cents, price.final_cents), (5999, 1799));
    assert_eq!(price.discount_percent, 70);
    assert_eq!(price.discount_ends_at, Some(1_796_950_800));
    assert!(price.is_discounted());

    let reviews = app.reviews.as_ref().expect("reviews");
    assert_eq!(reviews.total(), 919_492);
    assert_eq!(reviews.label.as_deref(), Some("Very Positive"));
    assert!((reviews.positive_ratio().expect("ratio") - 0.86).abs() < 0.005);
    assert_eq!(app.recent_reviews, None, "no cheap source, so not invented");

    assert_eq!(
        app.tags,
        [
            "Cyberpunk",
            "Open World",
            "RPG",
            "First-Person",
            "Futuristic"
        ]
    );
    assert_eq!(
        app.features,
        [
            "Single-player",
            "Steam Achievements",
            "Steam Cloud",
            "Steam Trading Cards",
            "Family Sharing",
            "Full controller support"
        ]
    );
    assert_eq!(app.deck, Some(DeckCompat::Verified));
    assert!(app.platforms.windows && app.platforms.mac && !app.platforms.linux);
    assert_eq!(app.developers, ["CD PROJEKT RED"]);
    assert_eq!(app.publishers, ["CD PROJEKT RED"]);
    assert_eq!(app.release.date.as_deref(), Some("2020-12-10"));
    assert!(!app.release.coming_soon && !app.release.early_access);
    assert_eq!(app.parent_app, None);

    // What was asked for.
    let sent = requests_to(&hosts.api, GET_ITEMS).await;
    let input: serde_json::Value =
        serde_json::from_str(&query(&sent[0], "input_json").expect("input_json")).expect("json");
    assert_eq!(input["ids"], json!([{"appid": 1_091_500}]));
    assert_eq!(
        input["context"],
        json!({"language": "english", "country_code": "US"})
    );
    assert_eq!(input["data_request"]["include_tag_count"], 20);
    for flag in [
        "include_basic_info",
        "include_reviews",
        "include_release",
        "include_platforms",
        "include_assets",
    ] {
        assert_eq!(input["data_request"][flag], true, "{flag}");
    }
    assert_eq!(query(&sent[0], "key"), None, "the key is never in the URL");
    assert!(hosts.store_page_requests().await.is_empty());
}

#[tokio::test]
async fn free_games_dlc_and_unknown_ids_are_told_apart() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_mixed.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    hosts
        .currency_probe(ok("appdetails_multi_price_overview.json"))
        .await;

    let dlc = AppId(2_138_330);
    let unknown = AppId(999_999_999);
    let apps = hosts
        .client()
        .apps(&[PORTAL_2, TF2, dlc, unknown], &us())
        .await
        .expect("apps");
    assert_eq!(apps.len(), 3, "the unknown id and the package are absent");

    let portal = by_id(&apps, PORTAL_2);
    let price = portal.price.as_ref().expect("price");
    assert_eq!((price.initial_cents, price.final_cents), (999, 999));
    assert_eq!(price.discount_percent, 0);
    assert_eq!(price.discount_ends_at, None);
    // Most relevant first; the tag without a known name is skipped.
    assert_eq!(portal.tags, ["Puzzle", "Singleplayer", "First-Person"]);
    assert_eq!(
        portal.features,
        [
            "Single-player",
            "Multi-player",
            "Co-op",
            "Steam Achievements",
            "Steam Cloud",
            "Steam Workshop",
            "Full controller support"
        ]
    );
    let reviews = portal.reviews.as_ref().expect("reviews");
    assert_eq!((reviews.positive, reviews.negative), (461_613, 4_663));
    assert_eq!(portal.release.date.as_deref(), Some("2011-04-19"));
    assert!(portal.platforms.linux);
    assert_eq!(
        portal.header_image.as_deref(),
        Some(
            "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620/header.jpg?t=1745363004"
        )
    );
    assert_eq!(
        portal.short_description.as_deref(),
        Some("The \"Perpetual Testing Initiative\" has been expanded.")
    );

    let tf2 = by_id(&apps, TF2);
    assert!(tf2.is_free);
    assert_eq!(tf2.price, None);
    assert_eq!(tf2.reviews, None);
    assert_eq!(tf2.deck, Some(DeckCompat::Unknown));

    let expansion = by_id(&apps, dlc);
    assert_eq!(expansion.kind, AppKind::Dlc);
    assert_eq!(expansion.parent_app, Some(CYBERPUNK));
    assert!(expansion.release.coming_soon);
    assert_eq!(expansion.deck, None, "no platform data at all");

    // Steam explicitly said the id is unknown: the rate-limited per-app
    // endpoint is not asked for a second opinion.
    assert!(hosts.store_page_requests().await.is_empty());
}

#[tokio::test]
async fn large_requests_are_split_into_batches() {
    let hosts = Hosts::start().await;
    Mock::given(path(GET_ITEMS))
        .respond_with(EveryAppExists)
        .mount(&hosts.api)
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;

    let mut ids: Vec<AppId> = (1..=120).map(AppId).collect();
    ids.extend([AppId(5), AppId(5), AppId(120)]);
    let apps = hosts.client().apps(&ids, &us()).await.expect("apps");

    let returned: BTreeSet<u32> = apps.iter().map(|app| app.app_id.0).collect();
    assert_eq!(apps.len(), 120, "duplicates in the request are collapsed");
    assert_eq!(returned, (1..=120).collect());

    let batches: Vec<Vec<u32>> = requests_to(&hosts.api, GET_ITEMS)
        .await
        .iter()
        .map(asked_ids)
        .collect();
    assert_eq!(batches.len(), 3);
    assert!(batches.iter().all(|batch| batch.len() <= 50));
    let asked: BTreeSet<u32> = batches.iter().flatten().copied().collect();
    assert_eq!(asked.len(), 120);
    assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 120);
    // Nothing had a price, so the currency was never looked up.
    assert!(requests_to(&hosts.store, APPDETAILS).await.is_empty());
}

#[tokio::test]
async fn store_pages_are_the_fallback_when_get_items_is_down() {
    let hosts = Hosts::start().await;
    hosts.api(GET_ITEMS, ResponseTemplate::new(503)).await;
    hosts
        .store_page(CYBERPUNK, "appdetails_1091500_discounted.json")
        .await;
    hosts.store_page(TF2, "appdetails_440_free.json").await;
    hosts
        .store_page(AppId(999_999_999), "appdetails_invalid_appid.json")
        .await;

    let apps = hosts
        .client()
        .apps(&[CYBERPUNK, TF2, AppId(999_999_999)], &us())
        .await
        .expect("fallback");
    assert_eq!(apps.len(), 2);

    let cyberpunk = by_id(&apps, CYBERPUNK);
    assert_eq!(cyberpunk.name, "Cyberpunk 2077");
    assert_eq!(cyberpunk.kind, AppKind::Game);
    let price = cyberpunk.price.as_ref().expect("price");
    assert_eq!(price.currency, "USD");
    assert_eq!((price.initial_cents, price.final_cents), (5999, 1799));
    assert_eq!(price.discount_percent, 70);
    assert_eq!(price.discount_ends_at, None);
    assert_eq!(cyberpunk.genres, ["RPG"]);
    assert!(cyberpunk.features.contains(&"Single-player".to_owned()));
    assert!(
        cyberpunk
            .features
            .contains(&"Full controller support".to_owned())
    );
    assert_eq!(cyberpunk.metacritic, Some(86));
    assert_eq!(cyberpunk.release.date.as_deref(), Some("2020-12-09"));
    assert!(cyberpunk.platforms.windows && cyberpunk.platforms.mac);
    assert!(
        cyberpunk
            .short_description
            .as_deref()
            .expect("description")
            .starts_with("Cyberpunk 2077 is an open-world")
    );
    assert!(cyberpunk.header_image.is_some());
    // What this endpoint cannot provide stays unknown.
    assert!(cyberpunk.tags.is_empty());
    assert_eq!(cyberpunk.reviews, None);
    assert_eq!(cyberpunk.deck, None);

    let tf2 = by_id(&apps, TF2);
    assert!(tf2.is_free);
    assert_eq!(tf2.price, None);
    assert_eq!(tf2.genres, ["Action", "Free To Play"]);
    assert_eq!(tf2.release.date.as_deref(), Some("2007-10-10"));

    let pages = hosts.store_page_requests().await;
    assert_eq!(pages.len(), 3);
    for page in &pages {
        assert_eq!(query(page, "cc").as_deref(), Some("us"));
        assert_eq!(query(page, "l").as_deref(), Some("english"));
        assert!(
            query(page, "filters")
                .expect("filters")
                .starts_with("basic,price_overview")
        );
        assert!(
            page.headers.get("x-webapi-key").is_none(),
            "wrong host for the key"
        );
    }
}

#[tokio::test]
async fn the_fallback_is_refused_for_more_apps_than_its_limit() {
    let hosts = Hosts::start().await;
    hosts.api(GET_ITEMS, ResponseTemplate::new(503)).await;

    let err = hosts
        .client()
        .with_fallback_limit(2)
        .apps(&[CYBERPUNK, TF2, PORTAL_2], &us())
        .await
        .expect_err("too many for the per-app endpoint");
    assert!(
        matches!(
            err,
            Error::Upstream {
                service: "Steam Web API",
                status: Some(503),
                ..
            }
        ),
        "{err:?}"
    );
    assert!(requests_to(&hosts.store, APPDETAILS).await.is_empty());
}

#[tokio::test]
async fn when_the_fallback_fails_too_the_primary_error_is_reported() {
    let hosts = Hosts::start().await;
    hosts.api(GET_ITEMS, ResponseTemplate::new(429)).await;
    hosts.store(APPDETAILS, ResponseTemplate::new(500)).await;

    let err = hosts
        .client()
        .apps(&[CYBERPUNK], &us())
        .await
        .expect_err("both sources down");
    assert!(
        matches!(
            err,
            Error::RateLimited {
                service: "Steam Web API",
                ..
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn an_app_get_items_leaves_out_is_looked_up_individually() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    hosts
        .currency_probe(ok("appdetails_multi_price_overview.json"))
        .await;
    hosts.store_page(TF2, "appdetails_440_free.json").await;

    let apps = hosts
        .client()
        .apps(&[CYBERPUNK, TF2], &us())
        .await
        .expect("apps");
    assert_eq!(apps.len(), 2);
    assert_eq!(by_id(&apps, TF2).name, "Team Fortress 2");
    assert_eq!(by_id(&apps, CYBERPUNK).tags.len(), 5);
    assert_eq!(hosts.store_page_requests().await.len(), 1);
}

#[tokio::test]
async fn a_failed_individual_lookup_only_leaves_that_app_out() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    hosts.store(APPDETAILS, ResponseTemplate::new(500)).await;

    let apps = hosts
        .client()
        .apps(&[CYBERPUNK, TF2], &us())
        .await
        .expect("the official answer stands");
    assert_eq!(apps.len(), 1);
    // The currency could not be confirmed either, so the table was used.
    assert_eq!(apps[0].price.as_ref().expect("price").currency, "USD");
}

#[tokio::test]
async fn tag_names_fall_back_to_the_store_and_are_fetched_once() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    hosts.api(TAG_LIST, ResponseTemplate::new(404)).await;
    Mock::given(path(POPULAR_TAGS))
        .respond_with(ok("populartags_english_first25.json"))
        .expect(1)
        .mount(&hosts.store)
        .await;
    hosts
        .currency_probe(ok("appdetails_multi_price_overview.json"))
        .await;

    let client = hosts.client();
    for _ in 0..2 {
        let apps = client.apps(&[CYBERPUNK], &us()).await.expect("apps");
        // Only the tags the smaller list knows are named.
        assert_eq!(apps[0].tags, ["RPG", "First-Person"]);
    }
    assert_eq!(requests_to(&hosts.api, TAG_LIST).await.len(), 1);
}

#[tokio::test]
async fn without_any_tag_list_apps_are_not_returned_tagless() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    hosts.api(TAG_LIST, ResponseTemplate::new(500)).await;
    hosts.store(POPULAR_TAGS, ResponseTemplate::new(500)).await;

    let err = hosts
        .client()
        .apps(&[CYBERPUNK], &us())
        .await
        .expect_err("no tag names");
    assert!(err.is_transient(), "{err:?}");
}

#[tokio::test]
async fn the_tag_list_survives_restarts_and_outages_through_the_cache() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    Mock::given(path(TAG_LIST))
        .respond_with(ok("synthetic/tag_list_store.json"))
        .up_to_n_times(1)
        .mount(&hosts.api)
        .await;
    hosts.api(TAG_LIST, ResponseTemplate::new(500)).await;
    hosts.store(POPULAR_TAGS, ResponseTemplate::new(500)).await;
    hosts
        .currency_probe(ok("appdetails_multi_price_overview.json"))
        .await;

    let clock = Arc::new(FixedClock::new(1_800_000_000));
    let cache = Arc::new(InMemoryCache::new(clock.clone()));
    let week = Duration::from_secs(7 * 24 * 3600);
    let new_client = || {
        hosts
            .client()
            .with_tag_cache(cache.clone(), clock.clone(), week)
    };

    let first = new_client().apps(&[CYBERPUNK], &us()).await.expect("apps");
    assert_eq!(first[0].tags.len(), 5);

    // A new process finds the list in the shared cache.
    let second = new_client().apps(&[CYBERPUNK], &us()).await.expect("apps");
    assert_eq!(second[0].tags.len(), 5);
    assert_eq!(requests_to(&hosts.api, TAG_LIST).await.len(), 1);

    // Past its lifetime, with Steam failing, the old list is still used.
    clock.advance(8 * 24 * 3600);
    let third = new_client().apps(&[CYBERPUNK], &us()).await.expect("apps");
    assert_eq!(third[0].tags.len(), 5);
    assert!(requests_to(&hosts.api, TAG_LIST).await.len() > 1);
}

#[tokio::test]
async fn the_currency_comes_from_the_store_and_is_asked_once_per_country() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    // The table would say GBP; the store's own answer wins.
    Mock::given(path(APPDETAILS))
        .and(query_param("filters", "price_overview"))
        .and(query_param("appids", "1091500"))
        .and(query_param("cc", "gb"))
        .respond_with(support::json(
            200,
            json!({"1091500": {"success": true, "data": {"price_overview": {
                "currency": "EUR", "initial": 5999, "final": 1799, "discount_percent": 70
            }}}}),
        ))
        .expect(1)
        .mount(&hosts.store)
        .await;

    let client = hosts.client();
    let uk = region("gb", "english");
    for _ in 0..2 {
        let apps = client.apps(&[CYBERPUNK], &uk).await.expect("apps");
        assert_eq!(apps[0].price.as_ref().expect("price").currency, "EUR");
    }
    let sent = requests_to(&hosts.api, GET_ITEMS).await;
    let input: serde_json::Value =
        serde_json::from_str(&query(&sent[0], "input_json").expect("input_json")).expect("json");
    assert_eq!(input["context"]["country_code"], "GB");
}

#[tokio::test]
async fn an_unconfirmed_currency_falls_back_to_the_table() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_1091500.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    hosts.currency_probe(ResponseTemplate::new(429)).await;

    let client = hosts.client();
    for (country, currency) in [("GB", "GBP"), ("DE", "EUR"), ("JP", "JPY"), ("AR", "USD")] {
        let apps = client
            .apps(&[CYBERPUNK], &region(country, "english"))
            .await
            .expect("apps");
        assert_eq!(
            apps[0].price.as_ref().expect("price").currency,
            currency,
            "{country}"
        );
    }
}

#[tokio::test]
async fn works_without_a_key_and_sends_none() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_mixed.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    hosts
        .currency_probe(ok("appdetails_multi_price_overview.json"))
        .await;

    let apps = hosts
        .client_with_key(None)
        .apps(&[PORTAL_2], &us())
        .await
        .expect("public data needs no key");
    assert_eq!(apps.len(), 1);
    for request in hosts.api.received_requests().await.expect("recorded") {
        assert!(request.headers.get("x-webapi-key").is_none());
    }
}

#[tokio::test]
async fn single_app_lookup_distinguishes_unknown_from_unavailable() {
    let hosts = Hosts::start().await;
    hosts
        .api(GET_ITEMS, ok("synthetic/get_items_mixed.json"))
        .await;
    hosts
        .api(TAG_LIST, ok("synthetic/tag_list_store.json"))
        .await;
    let client = hosts.client();
    assert_eq!(
        client
            .app(AppId(999_999_999), &us())
            .await
            .expect("answered"),
        None
    );

    let down = Hosts::start().await;
    down.api(GET_ITEMS, ResponseTemplate::new(500)).await;
    down.store(APPDETAILS, ResponseTemplate::new(500)).await;
    assert!(down.client().app(PORTAL_2, &us()).await.is_err());
}

#[tokio::test]
async fn search_returns_apps_with_prices_best_match_first() {
    let hosts = Hosts::start().await;
    Mock::given(method("GET"))
        .and(path(SEARCH))
        .and(query_param("term", "portal"))
        .and(query_param("cc", "us"))
        .and(query_param("l", "english"))
        .respond_with(ok("storesearch_portal.json"))
        .mount(&hosts.store)
        .await;
    let client = hosts.client();

    let hits = client.search("  portal ", &us(), 10).await.expect("search");
    let names: Vec<&str> = hits.iter().map(|hit| hit.name.as_str()).collect();
    assert_eq!(names, ["Portal 2", "Portal", "Portal Knights"]);
    assert_eq!(hits[0].app_id, PORTAL_2);
    let price = hits[0].price.as_ref().expect("price");
    assert_eq!(price.currency, "USD");
    assert_eq!((price.initial_cents, price.final_cents), (999, 999));
    assert_eq!(price.discount_percent, 0);

    assert_eq!(
        client
            .search("portal", &us(), 2)
            .await
            .expect("search")
            .len(),
        2
    );
    assert!(
        client
            .search("portal", &us(), 0)
            .await
            .expect("search")
            .is_empty()
    );
    let err = client
        .search("   ", &us(), 5)
        .await
        .expect_err("empty term");
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
}

#[tokio::test]
async fn search_skips_results_that_are_not_apps() {
    let hosts = Hosts::start().await;
    hosts
        .store(
            SEARCH,
            support::json(
                200,
                json!({"total": 4, "items": [
                    {"type": "bundle", "id": 232, "name": "Valve Complete Pack"},
                    {"type": "app", "id": 400, "name": "Portal"},
                    {"type": "app", "name": "no id"},
                    {"type": "app", "id": 440, "name": "Team Fortress 2", "price": []}
                ]}),
            ),
        )
        .await;
    let hits = hosts
        .client()
        .search("valve", &us(), 10)
        .await
        .expect("search");
    let ids: Vec<AppId> = hits.iter().map(|hit| hit.app_id).collect();
    assert_eq!(ids, [AppId(400), TF2]);
    assert!(hits.iter().all(|hit| hit.price.is_none()));
}

#[tokio::test]
async fn featured_lists_combine_the_store_front_and_the_charts() {
    let hosts = Hosts::start().await;
    Mock::given(path(FEATURED))
        .and(query_param("cc", "de"))
        .and(query_param("l", "german"))
        .respond_with(ok("featuredcategories.json"))
        .mount(&hosts.store)
        .await;
    hosts
        .api(MOST_PLAYED, ok("synthetic/most_played.json"))
        .await;

    let lists = hosts
        .client()
        .featured(&region("DE", "German"))
        .await
        .expect("featured");
    assert_eq!(
        lists.specials,
        [CYBERPUNK, AppId(1_174_180), AppId(3_768_760)]
    );
    assert_eq!(lists.coming_soon, [AppId(4_966_990)]);
    assert_eq!(lists.top_sellers, [AppId(4_165_910), AppId(1_675_200)]);
    assert_eq!(lists.new_releases, [AppId(5_569_950), AppId(5_577_930)]);
    assert_eq!(lists.most_played, [AppId(730), AppId(570)]);
}

#[tokio::test]
async fn featured_lists_survive_one_source_failing() {
    let no_charts = Hosts::start().await;
    no_charts
        .store(FEATURED, ok("featuredcategories.json"))
        .await;
    no_charts.api(MOST_PLAYED, ResponseTemplate::new(404)).await;
    let lists = no_charts
        .client()
        .featured(&us())
        .await
        .expect("store lists");
    assert_eq!(lists.specials.len(), 3);
    assert!(lists.most_played.is_empty());

    let no_store = Hosts::start().await;
    no_store.store(FEATURED, ResponseTemplate::new(500)).await;
    no_store
        .api(MOST_PLAYED, ok("synthetic/most_played.json"))
        .await;
    let lists = no_store.client().featured(&us()).await.expect("charts");
    assert!(lists.specials.is_empty());
    assert_eq!(lists.most_played.len(), 2);

    let nothing = Hosts::start().await;
    nothing.store(FEATURED, ResponseTemplate::new(500)).await;
    nothing.api(MOST_PLAYED, ResponseTemplate::new(500)).await;
    let err = nothing
        .client()
        .featured(&us())
        .await
        .expect_err("all down");
    assert!(
        matches!(
            err,
            Error::Upstream {
                service: "Steam store",
                ..
            }
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn most_played_follows_the_rank_not_the_array_order() {
    let hosts = Hosts::start().await;
    hosts.store(FEATURED, ok("featuredcategories.json")).await;
    hosts
        .api(
            MOST_PLAYED,
            support::json(
                200,
                json!({"response": {"ranks": [
                    {"rank": 3, "appid": 440},
                    {"rank": 1, "appid": 730},
                    {"appid": 10},
                    {"rank": "2", "appid": "570"},
                    {"rank": 4}
                ]}}),
            ),
        )
        .await;
    let lists = hosts.client().featured(&us()).await.expect("featured");
    assert_eq!(lists.most_played, [AppId(730), AppId(570), TF2, AppId(10)]);
}

#[tokio::test]
async fn a_malformed_region_is_rejected_before_any_request() {
    let hosts = Hosts::start().await;
    let client = hosts.client();
    let bad = region("USA", "english");
    assert!(matches!(
        client.apps(&[PORTAL_2], &bad).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.search("portal", &bad, 5).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.featured(&region("US", "english/../x")).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(
        hosts
            .api
            .received_requests()
            .await
            .expect("recorded")
            .is_empty()
    );
    assert!(
        hosts
            .store
            .received_requests()
            .await
            .expect("recorded")
            .is_empty()
    );
}
