//! HTTP clients for the Steam Web API, the Steam store and price trackers.
//!
//! This crate implements the Steam-facing ports of `steam-mcp-core`:
//!
//! | Port | Implementation | Source |
//! |---|---|---|
//! | `PlayerData` | [`SteamWebApi`] | `api.steampowered.com`, needs an API key |
//! | `Catalog` | [`SteamStore`] | `IStoreBrowseService/GetItems`, with the unofficial store endpoints as fallback |
//! | `PriceHistoryProvider` | [`IsThereAnyDeal`] | `api.isthereanydeal.com`, needs its own key |
//!
//! plus caching decorators ([`CachedCatalog`], [`CachedPriceHistory`],
//! [`CachedPlayerData`]) and Steam's OpenID sign-in ([`openid`]). Most
//! callers only need [`SteamClients::builder`], which wires all of it up.
//!
//! Steam's wire formats stay inside this crate; only the core model types
//! cross its boundary. Most of those formats could not be checked against
//! the live service when this was written (the build environment had no
//! route to Steam), so responses are parsed leniently and
//! `examples/live_smoke.rs` exists to confirm them with a real key.

mod cache;
mod clients;
mod de;
pub mod http;
mod itad;
pub mod openid;
mod region;
mod store;
mod text;
mod web_api;

pub use cache::{
    CacheTtls, CachedApp, CachedCatalog, CachedPlayerData, CachedPriceHistory, CatalogLookup,
};
pub use clients::{BaseUrls, RateLimits, SteamClients, SteamClientsBuilder};
pub use http::{ApiKey, HttpConfig, RateLimit, RetryPolicy, Upstream};
pub use itad::IsThereAnyDeal;
pub use store::{AppLookup, AppPage, AppSource, Availability, SteamStore};
pub use url::Url;
pub use web_api::SteamWebApi;
