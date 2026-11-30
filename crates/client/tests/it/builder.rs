//! The assembled clients, end to end against one mock server.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use steam_mcp_client::{
    BaseUrls, RateLimit, RateLimits, SteamClients, SteamClientsBuilder, Url, http,
};
use steam_mcp_core::ports::{CacheEntry, KeyValueCache};
use steam_mcp_core::testing::{FixedClock, InMemoryCache};
use steam_mcp_core::{AppId, Error, Result, SteamId};
use wiremock::matchers::{header, method, path, query_param_is_missing};
use wiremock::{Mock, MockServer};

use crate::support::{self, ITAD_KEY, STEAM_KEY, fast_http, ok, region};

/// A cache that records which namespaces were touched.
struct WatchedCache {
    inner: InMemoryCache<Arc<FixedClock>>,
    operations: AtomicUsize,
    written: Mutex<BTreeSet<String>>,
}

impl WatchedCache {
    fn touch(&self) {
        self.operations.fetch_add(1, Ordering::SeqCst);
    }

    fn written(&self) -> Vec<String> {
        self.written.lock().unwrap().iter().cloned().collect()
    }
}

#[async_trait]
impl KeyValueCache for WatchedCache {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<CacheEntry>> {
        self.touch();
        self.inner.get(namespace, key).await
    }

    async fn get_many(
        &self,
        namespace: &str,
        keys: &[String],
    ) -> Result<Vec<(String, CacheEntry)>> {
        self.touch();
        self.inner.get_many(namespace, keys).await
    }

    async fn put(&self, namespace: &str, key: &str, value: &str, ttl: u64) -> Result<()> {
        self.touch();
        self.written.lock().unwrap().insert(namespace.to_owned());
        self.inner.put(namespace, key, value, ttl).await
    }

    async fn put_many(
        &self,
        namespace: &str,
        entries: &[(String, String)],
        ttl: u64,
    ) -> Result<()> {
        self.touch();
        self.written.lock().unwrap().insert(namespace.to_owned());
        self.inner.put_many(namespace, entries, ttl).await
    }

    async fn purge_expired(&self, grace: u64) -> Result<u64> {
        self.touch();
        self.inner.purge_expired(grace).await
    }
}

struct Rig {
    server: MockServer,
    cache: Arc<WatchedCache>,
}

impl Rig {
    async fn start() -> Self {
        let clock = Arc::new(FixedClock::new(1_800_000_000));
        Rig {
            server: MockServer::start().await,
            cache: Arc::new(WatchedCache {
                inner: InMemoryCache::new(clock),
                operations: AtomicUsize::new(0),
                written: Mutex::new(BTreeSet::new()),
            }),
        }
    }

    fn builder(&self) -> SteamClientsBuilder {
        let base = Url::parse(&self.server.uri()).expect("url");
        SteamClients::builder(self.cache.clone(), Arc::new(FixedClock::new(1_800_000_000)))
            .http(fast_http())
            .base_urls(BaseUrls {
                steam_web_api: base.clone(),
                steam_store: base.clone(),
                itad: base,
            })
    }

    async fn mount(&self, verb: &str, route: &str, fixture: &str) {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ok(fixture))
            .mount(&self.server)
            .await;
    }

    async fn requests(&self) -> usize {
        self.server
            .received_requests()
            .await
            .expect("recorded")
            .len()
    }
}

fn robin() -> SteamId {
    "76561197960435530".parse().expect("steam id")
}

#[tokio::test]
async fn account_data_is_cached_in_memory_and_never_touches_the_shared_cache() {
    let rig = Rig::start().await;
    Mock::given(path("/IPlayerService/GetOwnedGames/v1/"))
        .and(header("x-webapi-key", STEAM_KEY))
        .respond_with(ok("synthetic/owned_games.json"))
        .expect(1)
        .mount(&rig.server)
        .await;
    rig.mount(
        "GET",
        "/ISteamUser/GetPlayerSummaries/v2/",
        "synthetic/player_summaries_public.json",
    )
    .await;
    rig.mount(
        "GET",
        "/IWishlistService/GetWishlist/v1/",
        "synthetic/wishlist.json",
    )
    .await;
    let clients = rig
        .builder()
        .steam_api_key(Some(STEAM_KEY))
        .build()
        .expect("clients");

    for _ in 0..2 {
        assert_eq!(
            clients
                .players
                .owned_games(robin())
                .await
                .expect("library")
                .len(),
            2
        );
        assert_eq!(
            clients
                .players
                .wishlist(robin())
                .await
                .expect("wishlist")
                .len(),
            2
        );
        clients
            .players
            .player_summary(robin())
            .await
            .expect("summary");
    }
    assert_eq!(rig.requests().await, 3, "the second round came from memory");
    assert_eq!(
        rig.cache.operations.load(Ordering::SeqCst),
        0,
        "personal data must not reach the shared cache"
    );
}

#[tokio::test]
async fn store_and_price_data_go_through_the_shared_cache() {
    let rig = Rig::start().await;
    rig.mount(
        "GET",
        "/IStoreBrowseService/GetItems/v1/",
        "synthetic/get_items_1091500.json",
    )
    .await;
    rig.mount(
        "GET",
        "/IStoreService/GetTagList/v1/",
        "synthetic/tag_list_store.json",
    )
    .await;
    rig.mount(
        "GET",
        "/api/appdetails",
        "appdetails_multi_price_overview.json",
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/lookup/id/shop/61/v1"))
        .and(header("itad-api-key", ITAD_KEY))
        .and(query_param_is_missing("key"))
        .respond_with(support::json(
            200,
            serde_json::json!({"app/1091500": "018d937f-21e1-728e-86d7-9acb3c59f2bb"}),
        ))
        .mount(&rig.server)
        .await;
    rig.mount(
        "POST",
        "/games/overview/v2",
        "synthetic/itad_overview_steam.json",
    )
    .await;

    let clients = rig
        .builder()
        .steam_api_key(Some(STEAM_KEY))
        .itad_api_key(Some(ITAD_KEY))
        .build()
        .expect("clients");
    let us = region("US", "english");
    let cyberpunk = AppId(1_091_500);
    let tracker = clients.price_history.as_ref().expect("configured");

    for _ in 0..2 {
        let app = clients
            .catalog
            .app(cyberpunk, &us)
            .await
            .expect("catalog")
            .found()
            .expect("listed");
        assert_eq!(app.name, "Cyberpunk 2077");
        assert_eq!(app.tags.len(), 5);
        assert_eq!(app.price.expect("price").currency, "USD");

        let history = tracker
            .price_history(cyberpunk, &us)
            .await
            .expect("history")
            .expect("tracked");
        assert_eq!(history.steam_low.expect("low").cents, 1799);
    }

    // GetItems + tag list + currency probe, then lookup + two overviews.
    assert_eq!(
        rig.requests().await,
        6,
        "the second round came from the cache"
    );
    assert_eq!(
        rig.cache.written(),
        ["itad.price_history.v2", "steam.app.v3", "steam.tags.v2"]
    );
}

#[tokio::test]
async fn without_keys_the_catalog_still_works() {
    let rig = Rig::start().await;
    rig.mount(
        "GET",
        "/IStoreBrowseService/GetItems/v1/",
        "synthetic/get_items_mixed.json",
    )
    .await;
    rig.mount(
        "GET",
        "/IStoreService/GetTagList/v1/",
        "synthetic/tag_list_store.json",
    )
    .await;
    rig.mount(
        "GET",
        "/api/appdetails",
        "appdetails_multi_price_overview.json",
    )
    .await;

    // Unset and blank environment variables both mean "no key".
    for (steam, itad) in [(None, None), (Some(""), Some("  "))] {
        let clients = rig
            .builder()
            .steam_api_key(steam)
            .itad_api_key(itad)
            .build()
            .expect("clients");

        assert!(clients.price_history.is_none());
        let err = clients
            .players
            .owned_games(robin())
            .await
            .expect_err("no key");
        assert!(matches!(err, Error::NotConfigured(_)), "{err:?}");

        let portal = clients
            .catalog
            .app(AppId(620), &region("US", "english"))
            .await
            .expect("catalog")
            .found()
            .expect("listed");
        assert_eq!(portal.name, "Portal 2");
    }
    for request in rig.server.received_requests().await.expect("recorded") {
        assert!(request.headers.get("x-webapi-key").is_none());
    }
}

#[tokio::test]
async fn keys_are_only_sent_over_https_or_to_loopback() {
    let rig = Rig::start().await;
    let insecure = BaseUrls {
        steam_web_api: Url::parse("http://api.steampowered.com").expect("url"),
        ..BaseUrls::default()
    };
    let result = rig
        .builder()
        .steam_api_key(Some(STEAM_KEY))
        .base_urls(insecure)
        .build();
    assert!(matches!(result.err(), Some(Error::InvalidInput(_))));

    let defaults = BaseUrls::default();
    assert_eq!(
        defaults.steam_web_api.as_str(),
        "https://api.steampowered.com/"
    );
    assert_eq!(
        defaults.steam_store.as_str(),
        "https://store.steampowered.com/"
    );
    assert_eq!(defaults.itad.as_str(), "https://api.isthereanydeal.com/");
    SteamClients::builder(rig.cache.clone(), Arc::new(FixedClock::new(0)))
        .build()
        .expect("the defaults are acceptable");
}

/// The limits are the operator's to set: the defaults suit one key's
/// published quota, a partner key or a busy server needs others.
#[tokio::test]
async fn rate_limits_are_configurable_and_a_full_queue_is_told_apart_from_a_429() {
    let rig = Rig::start().await;
    rig.mount(
        "GET",
        "/IPlayerService/GetOwnedGames/v1/",
        "synthetic/owned_games.json",
    )
    .await;
    Mock::given(path("/IWishlistService/GetWishlist/v1/"))
        .respond_with(wiremock::ResponseTemplate::new(429).insert_header("retry-after", "600"))
        .mount(&rig.server)
        .await;

    let defaults = RateLimits::default();
    assert_eq!(defaults.steam_web_api, RateLimit::STEAM_WEB_API);
    assert_eq!(defaults.steam_store, RateLimit::STEAM_STORE);
    assert_eq!(defaults.itad, RateLimit::ITAD);

    // One request, then a long wait for the next: the second caller is
    // told at once that this server's own queue is the reason.
    let one_request = RateLimit {
        burst: 1,
        per_second: 0.1,
        max_concurrent: 1,
        max_wait: Duration::from_millis(10),
    };
    let tight = rig
        .builder()
        .steam_api_key(Some(STEAM_KEY))
        .rate_limits(RateLimits {
            steam_web_api: one_request,
            ..RateLimits::default()
        })
        .build()
        .expect("clients");
    tight.players.owned_games(robin()).await.expect("library");
    let other: SteamId = "76561198000000000".parse().expect("steam id");
    let err = tight
        .players
        .owned_games(other)
        .await
        .expect_err("the queue is full");
    assert!(http::throttled_by_own_queue(&err), "{err:?}");
    assert!(
        matches!(err, Error::RateLimited { retry_after: Some(wait), .. }
            if wait <= Duration::from_secs(10)),
        "{err:?}"
    );
    assert!(err.to_string().contains("own request queue"), "{err}");
    assert_eq!(rig.requests().await, 1, "the refused request was not sent");

    // Steam saying 429 is the other condition.
    let roomy = rig
        .builder()
        .steam_api_key(Some(STEAM_KEY))
        .build()
        .expect("clients");
    let err = roomy
        .players
        .wishlist(robin())
        .await
        .expect_err("throttled by Steam");
    assert!(
        matches!(err, Error::RateLimited { service: "Steam Web API", retry_after: Some(wait) }
            if wait == Duration::from_secs(600)),
        "{err:?}"
    );
    assert!(!http::throttled_by_own_queue(&err));

    // A limit that allows nothing is a configuration error, not a hang.
    let nothing = RateLimit {
        per_second: 0.0,
        ..RateLimit::STEAM_WEB_API
    };
    let result = rig
        .builder()
        .rate_limits(RateLimits {
            itad: nothing,
            steam_store: nothing,
            ..RateLimits::default()
        })
        .build();
    assert!(matches!(result.err(), Some(Error::InvalidInput(_))));
}

/// The assembled catalog, end to end: when the store cannot answer for
/// more apps than may be looked up one by one, those apps are "not looked
/// up". They are not remembered as missing, and they are found as soon as
/// the store answers again.
#[tokio::test]
async fn apps_the_store_could_not_look_up_are_not_cached_as_missing() {
    let rig = Rig::start().await;
    let failing = Mock::given(path("/IStoreBrowseService/GetItems/v1/"))
        .respond_with(wiremock::ResponseTemplate::new(503))
        .mount_as_scoped(&rig.server)
        .await;
    rig.mount(
        "GET",
        "/IStoreService/GetTagList/v1/",
        "synthetic/tag_list_store.json",
    )
    .await;
    rig.mount(
        "GET",
        "/api/appdetails",
        "appdetails_multi_price_overview.json",
    )
    .await;
    let clients = rig
        .builder()
        .steam_api_key(Some(STEAM_KEY))
        .build()
        .expect("clients");
    let us = region("US", "english");
    let cyberpunk = AppId(1_091_500);
    let library: Vec<AppId> = std::iter::once(cyberpunk)
        .chain((1..=14).map(AppId))
        .collect();

    let lookup = clients
        .cached_catalog
        .lookup(&library, &us)
        .await
        .expect("lookup");
    assert!(lookup.found.is_empty());
    assert!(lookup.missing.is_empty(), "{:?}", lookup.missing);
    assert_eq!(lookup.unresolved.len(), 15);
    assert!(lookup.failure.is_some());
    let answer = clients
        .catalog
        .apps(&library, &us)
        .await
        .expect("answered per app");
    assert!(answer.found.is_empty() && answer.missing.is_empty());
    assert_eq!(answer.unresolved.len(), 15, "unknown, not nonexistent");
    assert!(answer.failure.is_some());
    assert!(
        !rig.cache.written().contains(&"steam.app.v3".to_owned()),
        "something was remembered about apps nobody looked up"
    );

    // The store answers again.
    drop(failing);
    rig.mount(
        "GET",
        "/IStoreBrowseService/GetItems/v1/",
        "synthetic/get_items_1091500.json",
    )
    .await;
    let lookup = clients
        .cached_catalog
        .lookup(&library, &us)
        .await
        .expect("lookup");
    assert_eq!(lookup.found.len(), 1);
    assert_eq!(lookup.found[0].page.app.name, "Cyberpunk 2077");
    assert_eq!(lookup.found[0].page.availability.visible, Some(true));
    assert!(!lookup.found[0].stale);
    assert_eq!(lookup.found[0].fetched_at, 1_800_000_000);
    assert_eq!(lookup.missing.len(), 14, "the store has now said so");
    assert!(lookup.unresolved.is_empty());

    // And now both answers are remembered: nothing more is asked.
    let before = rig.requests().await;
    let again = clients
        .cached_catalog
        .lookup(&library, &us)
        .await
        .expect("lookup");
    assert_eq!(again.found.len(), 1);
    assert_eq!(again.missing.len(), 14);
    assert_eq!(rig.requests().await, before);
}
