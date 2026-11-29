//! Assembling the clients the rest of the workspace uses.

use std::sync::Arc;

use steam_mcp_core::Result;
use steam_mcp_core::ports::{Catalog, Clock, KeyValueCache, PlayerData, PriceHistoryProvider};
use url::Url;

use crate::cache::{CacheTtls, CachedCatalog, CachedPlayerData, CachedPriceHistory};
use crate::http::{ApiKey, HttpConfig, RateLimit, Upstream};
use crate::itad::IsThereAnyDeal;
use crate::store::SteamStore;
use crate::web_api::SteamWebApi;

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

    /// Fails with [`steam_mcp_core::Error::InvalidInput`] when a base URL is
    /// not acceptable (see [`Upstream::new`]).
    pub fn build(self) -> Result<SteamClients> {
        // One `Upstream` per host, shared by everything that talks to that
        // host, so the per-host rate limit is enforced once.
        let web_api = Arc::new(Upstream::new(
            "Steam Web API",
            self.base_urls.steam_web_api,
            RateLimit::STEAM_WEB_API,
            &self.http,
        )?);
        let store = Arc::new(Upstream::new(
            "Steam store",
            self.base_urls.steam_store,
            RateLimit::STEAM_STORE,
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
        );

        let catalog = CachedCatalog::new(
            Arc::new(
                SteamStore::new(web_api, store, self.steam_api_key).with_tag_cache(
                    self.cache.clone(),
                    self.clock.clone(),
                    self.ttls.tags,
                ),
            ),
            self.cache.clone(),
            self.clock.clone(),
        )
        .with_ttls(self.ttls);

        let price_history = match self.itad_api_key {
            Some(key) => {
                let itad = Arc::new(Upstream::new(
                    "IsThereAnyDeal",
                    self.base_urls.itad,
                    RateLimit::ITAD,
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
            catalog: Arc::new(catalog),
            price_history,
        })
    }
}
