//! Assembling the clients the rest of the workspace uses.

use std::sync::Arc;
use std::time::Duration;

use steam_mcp_core::Result;
use steam_mcp_core::ports::{Catalog, Clock, KeyValueCache, PlayerData, PriceHistoryProvider};
use url::Url;

use crate::cache::{CacheTtls, CachedCatalog, CachedPlayerData, CachedPriceHistory};
use crate::http::{ApiKey, HttpConfig, RateLimit, Upstream};
use crate::itad::IsThereAnyDeal;
use crate::store::{DEFAULT_BATCH_MAX_WAIT, SteamStore};
use crate::web_api::SteamWebApi;

/// How hard each upstream may be driven, and how long requests may queue
/// for it inside this process.
///
/// The defaults follow the published quotas. Change them when the quota
/// differs (a partner key), or when the server is shared by many users and
/// the queueing times need tuning. A request that would queue longer than
/// its limit fails with `Error::RateLimited` naming this server's own
/// queue (see [`crate::http::throttled_by_own_queue`]), which is a
/// different condition from the upstream answering 429.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimits {
    pub steam_web_api: RateLimit,
    pub steam_store: RateLimit,
    pub itad: RateLimit,
    /// How long a batch of store metadata (the bulk of the work for a
    /// cold library) may queue for the Web API. Longer than
    /// `steam_web_api.max_wait`, which applies to everything else,
    /// because a batch is worth waiting for: failing one fails the
    /// analysis of a whole library.
    pub batch_max_wait: Duration,
}

impl Default for RateLimits {
    fn default() -> Self {
        RateLimits {
            steam_web_api: RateLimit::STEAM_WEB_API,
            steam_store: RateLimit::STEAM_STORE,
            itad: RateLimit::ITAD,
            batch_max_wait: DEFAULT_BATCH_MAX_WAIT,
        }
    }
}

/// Where each upstream lives. Only tests and unusual deployments (an
/// egress proxy, a recorded-response server) need anything but the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrls {
    pub steam_web_api: Url,
    pub steam_store: Url,
    pub itad: Url,
}

impl Default for BaseUrls {
    fn default() -> Self {
        let url = |text: &str| Url::parse(text).expect("the default base URLs are valid");
        BaseUrls {
            steam_web_api: url("https://api.steampowered.com"),
            steam_store: url("https://store.steampowered.com"),
            itad: url("https://api.isthereanydeal.com"),
        }
    }
}

/// The Steam-facing ports, cached and rate limited, ready to hand to the
/// advisor.
pub struct SteamClients {
    /// Always present. Without a Steam API key every call fails with
    /// [`steam_mcp_core::Error::NotConfigured`], which the MCP layer turns
    /// into setup instructions.
    pub players: Arc<dyn PlayerData>,
    /// Works with or without a Steam API key.
    pub catalog: Arc<dyn Catalog>,
    /// The same catalog as `catalog`, as its own type, for
    /// [`CachedCatalog::lookup`]: unlike the port it tells apps the store
    /// has no page for apart from apps that could not be looked up, and
    /// says how old each page is and what the store said about its
    /// availability.
    pub cached_catalog: Arc<CachedCatalog>,
    /// Present only when an IsThereAnyDeal key was given.
    pub price_history: Option<Arc<dyn PriceHistoryProvider>>,
}

impl SteamClients {
    /// Starts a builder. `cache` receives public store data only; per-user
    /// data is kept in process memory. `clock` decides freshness.
    pub fn builder(cache: Arc<dyn KeyValueCache>, clock: Arc<dyn Clock>) -> SteamClientsBuilder {
        SteamClientsBuilder {
            cache,
            clock,
            steam_api_key: None,
            itad_api_key: None,
            base_urls: BaseUrls::default(),
            http: HttpConfig::default(),
            ttls: CacheTtls::default(),
            limits: RateLimits::default(),
        }
    }
}

/// See [`SteamClients::builder`].
pub struct SteamClientsBuilder {
    cache: Arc<dyn KeyValueCache>,
    clock: Arc<dyn Clock>,
    steam_api_key: Option<ApiKey>,
    itad_api_key: Option<ApiKey>,
    base_urls: BaseUrls,
    http: HttpConfig,
    ttls: CacheTtls,
    limits: RateLimits,
}

impl SteamClientsBuilder {
    /// The Steam Web API key. `None` and blank strings both mean "not
    /// configured", so an unset or empty environment variable can be passed
    /// straight through.
    pub fn steam_api_key(mut self, key: Option<&str>) -> Self {
        self.steam_api_key = key.and_then(ApiKey::new);
        self
    }

    /// The IsThereAnyDeal API key, with the same handling of blanks.
    pub fn itad_api_key(mut self, key: Option<&str>) -> Self {
        self.itad_api_key = key.and_then(ApiKey::new);
        self
    }

    pub fn base_urls(mut self, base_urls: BaseUrls) -> Self {
        self.base_urls = base_urls;
        self
    }

    pub fn http(mut self, http: HttpConfig) -> Self {
        self.http = http;
        self
    }

    pub fn ttls(mut self, ttls: CacheTtls) -> Self {
        self.ttls = ttls;
        self
    }

    /// Request rates and queueing times per upstream.
    pub fn rate_limits(mut self, limits: RateLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Fails with [`steam_mcp_core::Error::InvalidInput`] when a base URL
    /// or a rate limit is not acceptable (see [`Upstream::new`]).
    pub fn build(self) -> Result<SteamClients> {
        // One `Upstream` per host, shared by everything that talks to that
        // host, so the per-host rate limit is enforced once.
        let web_api = Arc::new(Upstream::new(
            "Steam Web API",
            self.base_urls.steam_web_api,
            self.limits.steam_web_api,
            &self.http,
        )?);
        let store = Arc::new(Upstream::new(
            "Steam store",
            self.base_urls.steam_store,
            self.limits.steam_store,
            &self.http,
        )?);

        let players = CachedPlayerData::with_limits(
            Arc::new(SteamWebApi::new(
                web_api.clone(),
                self.steam_api_key.clone(),
            )),
            self.clock.clone(),
            self.ttls.player,
            CachedPlayerData::DEFAULT_CAPACITY,
        )
        .with_private_profile_ttl(self.ttls.private_profile);

        // `over`, not `new`: the store says which apps it has no page for
        // and which it could not look up, and only the first is cached.
        let catalog = CachedCatalog::over(
            Arc::new(
                SteamStore::new(web_api, store, self.steam_api_key)
                    .with_batch_max_wait(self.limits.batch_max_wait)
                    .with_tag_cache(self.cache.clone(), self.clock.clone(), self.ttls.tags),
            ),
            self.cache.clone(),
            self.clock.clone(),
        )
        .with_ttls(self.ttls);
        let cached_catalog = Arc::new(catalog);

        let price_history = match self.itad_api_key {
            Some(key) => {
                let itad = Arc::new(Upstream::new(
                    "IsThereAnyDeal",
                    self.base_urls.itad,
                    self.limits.itad,
                    &self.http,
                )?);
                let cached = CachedPriceHistory::new(
                    Arc::new(IsThereAnyDeal::new(itad, key)),
                    self.cache,
                    self.clock,
                )
                .with_ttls(self.ttls);
                Some(Arc::new(cached) as Arc<dyn PriceHistoryProvider>)
            }
            None => None,
        };

        Ok(SteamClients {
            players: Arc::new(players),
            catalog: cached_catalog.clone(),
            cached_catalog,
            price_history,
        })
    }
}
