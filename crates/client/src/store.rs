//! Public store data: app details, search and the featured lists.
//!
//! Two hosts are involved. The Web API host serves the official, batched
//! `IStoreBrowseService/GetItems` and the charts; the store host serves
//! unofficial JSON endpoints that are rate limited per IP and may disappear
//! (Valve removed `appreviews` in October 2026). The official source is
//! always tried first, and each unofficial endpoint sits behind one method
//! here so that replacing it is a local change.
//!
//! # Found, missing, or not looked up
//!
//! This module keeps the three possible answers per app apart
//! ([`AppLookup`], and [`steam_mcp_core::ports::CatalogAnswer`] through
//! the `Catalog` port): a page was **found**; the store was asked and
//! **has no page** for the app in that country; or the app could **not be
//! looked up** because the source that would know failed. Only the second
//! is ever remembered as "does not exist" by the cache above.
//!
//! A page that was found also says whether the app can be bought in the
//! country ([`steam_mcp_core::model::Availability`]): the store lists
//! games it does not sell everywhere, and games it no longer sells at
//! all, and neither is a game without a price.

mod appdetails;
mod currency;
mod items;
mod tags;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use steam_mcp_core::model::{FeaturedLists, Price, Region, SearchHit, StoreApp};
use steam_mcp_core::ports::{Catalog, CatalogAnswer, CatalogApp, Clock, KeyValueCache};
use steam_mcp_core::{AppId, Error, Result};

use crate::de;
use crate::http::{ApiKey, Request, Upstream};
use crate::region::Locale;
use crate::text;
use crate::web_api::KEY_HEADER;

use self::currency::{Currencies, Lookup};
use self::tags::TagDirectory;

pub(crate) use self::tags::DEFAULT_TTL as DEFAULT_TAG_TTL;

/// Apps per `GetItems` call. The cap is undocumented; 50 keeps the
/// URL-encoded request near 2 kB, far from any plausible URL limit.
const ITEMS_BATCH: usize = 50;

/// `GetItems` batches in flight at once. The upstream's own concurrency cap
/// applies as well; this keeps one large library from occupying all of it.
const ITEMS_CONCURRENCY: usize = 3;

/// `appdetails` calls in flight at once during a fallback.
const FALLBACK_CONCURRENCY: usize = 2;

/// Most apps one `apps` call may look up through the per-app fallback. The
/// store host allows about 200 requests per five minutes for all users
/// together, so a whole library must never be fetched this way.
const DEFAULT_FALLBACK_LIMIT: usize = 10;

/// How long a metadata batch may queue for the Web API by default. Batches
/// are what a cold library costs; they are worth waiting for longer than a
/// single interactive lookup, because failing one fails the whole profile.
pub(crate) const DEFAULT_BATCH_MAX_WAIT: Duration = Duration::from_secs(25);

/// Longest search term sent to the store, in characters.
const MAX_SEARCH_TERM_CHARS: usize = 200;

/// Most hits one search returns, whatever the caller asks for.
pub(crate) const MAX_SEARCH_HITS: usize = 50;

/// Most apps kept per featured list.
const MAX_FEATURED_APPS: usize = 200;

/// What the store said about an app's availability in the requested
/// country, as raw flags. The page itself carries what they mean
/// ([`steam_mcp_core::model::Availability`], see [`Availability::meaning`]);
/// the flags travel next to the page ([`AppPage`]) and are kept with it in
/// the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Availability {
    /// Steam's `visible`: whether the page is shown in the country.
    /// `None` when the source did not say (the per-app fallback never
    /// does).
    #[serde(default)]
    pub visible: Option<bool>,
    /// Steam's `unvailable_for_country_restriction` (their spelling): the
    /// app exists but is not offered in the country.
    #[serde(default)]
    pub restricted_in_country: bool,
}

impl Availability {
    /// What the flags mean for someone who wants to buy the app: a
    /// country restriction first (the app exists and is sold elsewhere),
    /// then a hidden page (delisted or withdrawn), otherwise available.
    /// A source that says nothing is taken to mean available.
    pub fn meaning(&self) -> steam_mcp_core::model::Availability {
        use steam_mcp_core::model::Availability as Meaning;
        if self.restricted_in_country {
            Meaning::NotSoldInCountry
        } else if self.visible == Some(false) {
            Meaning::Delisted
        } else {
            Meaning::Available
        }
    }

    /// The flags that mean `meaning`, for pages from a source that only
    /// reports the meaning.
    pub fn of(meaning: steam_mcp_core::model::Availability) -> Self {
        use steam_mcp_core::model::Availability as Meaning;
        match meaning {
            Meaning::Available => Availability::default(),
            Meaning::NotSoldInCountry => Availability {
                visible: None,
                restricted_in_country: true,
            },
            Meaning::Delisted => Availability {
                visible: Some(false),
                restricted_in_country: false,
            },
        }
    }
}

/// A store page together with what else the store said about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppPage {
    pub app: StoreApp,
    #[serde(default)]
    pub availability: Availability,
}

/// The outcome of looking up a set of apps, with every requested id in
/// exactly one of the three lists.
#[derive(Debug, Default)]
pub struct AppLookup {
    /// The store has a page.
    pub found: Vec<AppPage>,
    /// The store was asked and has no page for the app in this country
    /// (unknown id, delisted, or not offered there).
    pub missing: Vec<AppId>,
    /// Nobody could be asked: the lookup that covers these apps failed.
    /// They may well exist.
    pub unresolved: Vec<AppId>,
    /// Why, when `unresolved` is not empty.
    pub failure: Option<Error>,
}

/// A store that reports each page with the store's raw availability
/// flags. [`crate::CachedCatalog`] asks through this trait when its
/// source offers it, and keeps the flags with the page.
#[async_trait]
pub trait AppSource: Send + Sync {
    /// Looks up each of `ids` once. Fails as a whole only for requests
    /// that can never work (a malformed region); upstream failures are
    /// reported per app in [`AppLookup::unresolved`].
    async fn lookup(&self, ids: &[AppId], region: &Region) -> Result<AppLookup>;
}

/// [`Catalog`] backed by the Steam Web API and the Steam store.
///
/// Works without an API key: the store methods used here are public. A key
/// is sent when present, which is harmless and may raise the rate limit.
pub struct SteamStore {
    api: Arc<Upstream>,
    store: Arc<Upstream>,
    key: Option<ApiKey>,
    tags: TagDirectory,
    currencies: Currencies,
    /// Held while the store is asked for a country's currency, so that
    /// concurrent requests wait for one probe instead of each sending one.
    currency_probe: tokio::sync::Mutex<()>,
    fallback_limit: usize,
    batch_max_wait: Duration,
}

impl std::fmt::Debug for SteamStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteamStore")
            .field("api", &self.api)
            .field("store", &self.store)
            .field("fallback_limit", &self.fallback_limit)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct ItemsEnvelope {
    #[serde(default, deserialize_with = "de::lenient")]
    response: Option<items::Items>,
}

#[derive(Deserialize)]
struct SearchResults {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    items: Vec<SearchItem>,
}

#[derive(Deserialize)]
struct SearchItem {
    /// `app` for apps; bundles and packages use other values and their ids
    /// are not app ids.
    #[serde(default, rename = "type", deserialize_with = "de::opt_string")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "de::opt_u32")]
    id: Option<u32>,
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de::lenient")]
    price: Option<SearchPrice>,
}

#[derive(Deserialize)]
struct SearchPrice {
    #[serde(default, deserialize_with = "de::opt_string")]
    currency: Option<String>,
    #[serde(default, deserialize_with = "de::opt_u64")]
    initial: Option<u64>,
    #[serde(default, rename = "final", deserialize_with = "de::opt_u64")]
    final_price: Option<u64>,
}

#[derive(Deserialize)]
struct FeaturedCategories {
    #[serde(default, deserialize_with = "de::lenient")]
    specials: Option<FeaturedCategory>,
    #[serde(default, deserialize_with = "de::lenient")]
    top_sellers: Option<FeaturedCategory>,
    #[serde(default, deserialize_with = "de::lenient")]
    new_releases: Option<FeaturedCategory>,
    #[serde(default, deserialize_with = "de::lenient")]
    coming_soon: Option<FeaturedCategory>,
}

#[derive(Deserialize)]
struct FeaturedCategory {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    items: Vec<FeaturedItem>,
}

#[derive(Deserialize)]
struct FeaturedItem {
    #[serde(default, deserialize_with = "de::opt_u32")]
    id: Option<u32>,
    /// 0 for apps; packages and bundles use 1 and 2.
    #[serde(default, rename = "type", deserialize_with = "de::u64_or_zero")]
    kind: u64,
}

#[derive(Deserialize)]
struct ChartsEnvelope {
    #[serde(default, deserialize_with = "de::lenient")]
    response: Option<Charts>,
}

#[derive(Deserialize)]
struct Charts {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    ranks: Vec<Rank>,
}

#[derive(Deserialize)]
struct Rank {
    #[serde(default, deserialize_with = "de::opt_u64")]
    rank: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_u32")]
    appid: Option<u32>,
}

/// What one `GetItems` batch said about the ids it was asked for.
struct Batch<'a> {
    asked: &'a [AppId],
    answer: Result<HashMap<AppId, items::StoreItem>>,
}

impl SteamStore {
    /// `api` is the Web API host (share it with [`crate::SteamWebApi`]),
    /// `store` the store host.
    pub fn new(api: Arc<Upstream>, store: Arc<Upstream>, key: Option<ApiKey>) -> Self {
        SteamStore {
            tags: TagDirectory::new(api.clone(), store.clone(), key.clone()),
            api,
            store,
            key,
            currencies: Currencies::default(),
            currency_probe: tokio::sync::Mutex::new(()),
            fallback_limit: DEFAULT_FALLBACK_LIMIT,
            batch_max_wait: DEFAULT_BATCH_MAX_WAIT,
        }
    }

    /// Sets how long a `GetItems` batch may queue behind other requests
    /// to the Web API before it is given up. The default is longer than
    /// the upstream's own `max_wait`, because batches are background work
    /// for a whole library.
    pub fn with_batch_max_wait(mut self, max_wait: Duration) -> Self {
        self.batch_max_wait = max_wait;
        self
    }

    /// Keeps the tag dictionary in `cache` for `ttl`, so it survives
    /// restarts. Without this it is kept in process memory only.
    pub fn with_tag_cache(
        mut self,
        cache: Arc<dyn KeyValueCache>,
        clock: Arc<dyn Clock>,
        ttl: Duration,
    ) -> Self {
        self.tags.persist_in(cache, clock, ttl);
        self
    }

    /// Sets how many apps one [`Catalog::apps`] call may fetch through the
    /// rate-limited per-app fallback; 0 disables the fallback. The fallback
    /// is used only for apps whose `GetItems` batch failed, never for apps
    /// a successful batch left out.
    pub fn with_fallback_limit(mut self, limit: usize) -> Self {
        self.fallback_limit = limit;
        self
    }

    async fn items(
        &self,
        ids: &[AppId],
        locale: &Locale,
    ) -> Result<HashMap<AppId, items::StoreItem>> {
        let input_json = items::request(ids, locale).to_string();
        let make = |with_key: bool| {
            let mut request = Request::get("/IStoreBrowseService/GetItems/v1/")
                .query("input_json", input_json.clone())
                .max_wait(self.batch_max_wait);
            if with_key {
                request = request.key_header(KEY_HEADER, self.key.as_ref());
            }
            request
        };
        let reply = match self.api.send(&make(true)).await?.success() {
            Ok(reply) => reply,
            // GetItems is a public endpoint: if the configured key is rejected,
            // retry anonymously so public catalog lookups still work.
            Err(Error::Unauthorized(_)) if self.key.is_some() => {
                self.api.send(&make(false)).await?.success()?
            }
            Err(error) => return Err(error),
        };
        let items = reply
            .json::<ItemsEnvelope>()?
            .response
            .ok_or_else(|| reply.unexpected("the answer has no usable `response` object"))?;
        if !ids.is_empty() && items.store_items.is_empty() {
            return Err(reply.unexpected("GetItems returned no store_items"));
        }
        Ok(items
            .store_items
            .into_iter()
            .filter_map(|item| Some((item.app_id()?, item)))
            .collect())
    }

    fn appdetails_request(id: AppId, locale: &Locale, filters: &str) -> Request {
        Request::get("/api/appdetails")
            .query("appids", id.to_string())
            // Without `cc` the price follows the server's IP address.
            .query("cc", locale.cc.clone())
            .query("l", locale.language.clone())
            .query("filters", filters)
    }

    async fn appdetails(
        &self,
        id: AppId,
        locale: &Locale,
        filters: &str,
    ) -> Result<appdetails::Entry> {
        let request = Self::appdetails_request(id, locale, filters);
        let reply = self.store.send(&request).await?.success()?;
        let mut parsed = appdetails::parse(reply.json()?)
            .ok_or_else(|| reply.unexpected("appdetails answer was not a JSON object"))?;
        parsed
            .remove(&id.to_string())
            .ok_or_else(|| reply.unexpected("appdetails answer omitted the requested app"))
    }

    async fn batch<'a>(&self, asked: &'a [AppId], locale: &Locale) -> Batch<'a> {
        Batch {
            asked,
            answer: self.items(asked, locale).await,
        }
    }

    /// One app from the per-app endpoint; `Ok(None)` when the store does not
    /// list it in this country.
    async fn app_details(&self, id: AppId, locale: &Locale) -> Result<Option<StoreApp>> {
        Ok(self
            .appdetails(id, locale, appdetails::FILTERS)
            .await?
            .into_app(id))
    }

    async fn app_details_many(
        &self,
        ids: &[AppId],
        locale: &Locale,
    ) -> Vec<(AppId, Result<Option<StoreApp>>)> {
        let lookups: Vec<_> = ids
            .iter()
            .map(|id| async move { (*id, self.app_details(*id, locale).await) })
            .collect();
        stream::iter(lookups)
            .buffer_unordered(FALLBACK_CONCURRENCY)
            .collect()
            .await
    }

    /// The ISO currency code for prices in the locale's country.
    ///
    /// `priced` must be apps that have a positive price there; up to three
    /// are tried when the country's currency is not known yet, so a single
    /// bundle-only or region-restricted app does not force a guess.
    async fn currency(&self, locale: &Locale, priced: &[AppId]) -> String {
        if let Lookup::Use(code) = self.currencies.lookup(&locale.country) {
            return code;
        }
        // One probe at a time: whoever waited here finds the answer of the
        // one that went first.
        let _probing = self.currency_probe.lock().await;
        match self.currencies.lookup(&locale.country) {
            Lookup::Use(code) => code,
            Lookup::Probe => {
                let mut confirmed = None;
                for &app in priced.iter().take(3) {
                    match self.appdetails(app, locale, "price_overview").await {
                        Ok(entry) => {
                            if let Some(code) = entry.currency() {
                                confirmed = Some(code);
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                country = %locale.country,
                                "could not confirm the store currency; using the built-in table"
                            );
                            break;
                        }
                    }
                }
                self.currencies.learn(&locale.country, confirmed)
            }
        }
    }

    async fn featured_categories(&self, locale: &Locale) -> Result<FeaturedCategories> {
        let request = Request::get("/api/featuredcategories")
            .query("cc", locale.cc.clone())
            .query("l", locale.language.clone());
        self.store.send(&request).await?.success()?.json()
    }

    async fn most_played(&self) -> Result<Vec<AppId>> {
        let path = "/ISteamChartsService/GetMostPlayedGames/v1/";
        let request = Request::get(path).key_header(KEY_HEADER, self.key.as_ref());
        let reply = match self.api.send(&request).await?.success() {
            Ok(reply) => reply,
            Err(Error::Unauthorized(_)) if self.key.is_some() => {
                self.api.send(&Request::get(path)).await?.success()?
            }
            Err(error) => return Err(error),
        };
        let mut ranks = reply
            .json::<ChartsEnvelope>()?
            .response
            .ok_or_else(|| reply.unexpected("the answer has no usable `response` object"))?
            .ranks;
        ranks.sort_by_key(|rank| rank.rank.unwrap_or(u64::MAX));
        Ok(unique(ranks.into_iter().filter_map(|rank| rank.appid)))
    }
}

/// App ids in first-seen order, without repeats, at most
/// [`MAX_FEATURED_APPS`] of them.
fn unique(ids: impl IntoIterator<Item = u32>) -> Vec<AppId> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| seen.insert(*id))
        .map(AppId)
        .take(MAX_FEATURED_APPS)
        .collect()
}

fn app_ids(category: Option<FeaturedCategory>) -> Vec<AppId> {
    unique(
        category
            .map(|category| category.items)
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item.kind == 0)
            .filter_map(|item| item.id),
    )
}

#[async_trait]
impl AppSource for SteamStore {
    /// Order of work: `GetItems` in batches; the per-app fallback for
    /// batches that failed, when they are few apps; then tag names and the
    /// currency for whatever `GetItems` returned.
    ///
    /// An app is **missing** when `GetItems` answered for its batch and
    /// either reported the id as unknown or left it out, or when the
    /// per-app endpoint answered "no such page here". Such apps are not
    /// looked up a second time: the official source has spoken, and old
    /// libraries are full of delisted games that would otherwise each cost
    /// a request to the tightly limited store host on every analysis.
    ///
    /// An app is **unresolved** when its batch failed and the fallback was
    /// not allowed (too many apps) or failed too, or when its page was
    /// found but the tag dictionary could not be obtained (a page without
    /// tags would look complete and poison every cache above).
    ///
    /// Apps that came from the fallback have no tags, review summary or
    /// Deck rating, because that endpoint does not carry them.
    async fn lookup(&self, ids: &[AppId], region: &Region) -> Result<AppLookup> {
        let locale = Locale::new(region)?;
        let mut seen = HashSet::new();
        let ids: Vec<AppId> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();

        // The futures are created up front (they do nothing until polled)
        // and the stream only bounds how many run at once.
        let batches: Vec<_> = ids
            .chunks(ITEMS_BATCH)
            .map(|asked| self.batch(asked, &locale))
            .collect();
        let batches: Vec<Batch<'_>> = stream::iter(batches)
            .buffer_unordered(ITEMS_CONCURRENCY)
            .collect()
            .await;

        let mut lookup = AppLookup::default();
        let mut found = Vec::new();
        let mut failed = Vec::new();
        for batch in batches {
            match batch.answer {
                Ok(mut items) => {
                    for id in batch.asked {
                        match items.remove(id) {
                            Some(item) if item.is_usable() => found.push((*id, item)),
                            // Reported as unknown, or left out of an answer
                            // that did arrive: the store has no page.
                            Some(_) | None => lookup.missing.push(*id),
                        }
                    }
                }
                Err(error) => {
                    failed.extend_from_slice(batch.asked);
                    lookup.failure.get_or_insert(error);
                }
            }
        }

        if let Some(error) = &lookup.failure {
            if failed.len() > self.fallback_limit {
                lookup.unresolved.append(&mut failed);
            } else {
                tracing::warn!(
                    %error,
                    apps = failed.len(),
                    "GetItems failed; using the per-app store endpoint instead"
                );
                for (id, fallback) in self.app_details_many(&failed, &locale).await {
                    match fallback {
                        Ok(Some(app)) => lookup.found.push(AppPage {
                            app,
                            availability: Availability::default(),
                        }),
                        Ok(None) => lookup.missing.push(id),
                        Err(fallback_error) => {
                            tracing::warn!(
                                error = %fallback_error,
                                "the per-app store endpoint failed too"
                            );
                            // The primary source's failure stays the one
                            // to report.
                            lookup.unresolved.push(id);
                        }
                    }
                }
            }
        }

        if !found.is_empty() {
            match self.tags.names(&locale.language).await {
                Ok(tag_names) => {
                    let priced: Vec<AppId> = found
                        .iter()
                        .filter(|(_, item)| item.has_price())
                        .map(|(id, _)| *id)
                        .collect();
                    let currency = if priced.is_empty() {
                        None
                    } else {
                        Some(self.currency(&locale, &priced).await)
                    };
                    lookup.found.extend(found.into_iter().map(|(id, item)| {
                        let availability = item.availability();
                        AppPage {
                            app: item.into_app(id, &tag_names, currency.as_deref()),
                            availability,
                        }
                    }));
                }
                Err(error) => {
                    lookup
                        .unresolved
                        .extend(found.into_iter().map(|(id, _)| id));
                    lookup.failure.get_or_insert(error);
                }
            }
        }
        if lookup.unresolved.is_empty() {
            lookup.failure = None;
        }
        Ok(lookup)
    }
}

#[async_trait]
impl Catalog for SteamStore {
    /// [`AppSource::lookup`] as the port reports it. Every page was
    /// fetched just now, so none is stale.
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        let lookup = self.lookup(ids, region).await?;
        let fetched_at = jiff::Timestamp::now().as_second();
        Ok(CatalogAnswer {
            found: lookup
                .found
                .into_iter()
                .map(|page| CatalogApp {
                    app: page.app,
                    fetched_at,
                    stale: false,
                })
                .collect(),
            missing: lookup.missing,
            unresolved: lookup.unresolved,
            failure: lookup.failure,
        })
    }

    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        let locale = Locale::new(region)?;
        let term = search_term(term)?;
        let request = Request::get("/api/storesearch/")
            .query("term", term)
            .query("cc", locale.cc)
            .query("l", locale.language);
        let results: SearchResults = self.store.send(&request).await?.success()?.json()?;
        Ok(results
            .items
            .into_iter()
            .filter(|item| item.kind.as_deref().is_none_or(|kind| kind == "app"))
            .filter_map(|item| {
                Some(SearchHit {
                    app_id: AppId(item.id?),
                    name: text::clean_opt(item.name, text::MAX_NAME_CHARS)?,
                    price: item.price.and_then(search_price),
                })
            })
            .take(limit.min(MAX_SEARCH_HITS))
            .collect())
    }

    /// The store's featured lists plus the most-played chart.
    ///
    /// The two come from different hosts. If one of them fails, the lists
    /// from the other are still returned (the failed ones stay empty and
    /// the failure is logged); only when both fail is that an error.
    async fn featured(&self, region: &Region) -> Result<FeaturedLists> {
        let locale = Locale::new(region)?;
        let (categories, most_played) =
            tokio::join!(self.featured_categories(&locale), self.most_played());
        let mut lists = FeaturedLists::default();
        match (categories, most_played) {
            (Err(error), Err(_)) => return Err(error),
            (categories, most_played) => {
                match categories {
                    Ok(categories) => {
                        lists.specials = app_ids(categories.specials);
                        lists.top_sellers = app_ids(categories.top_sellers);
                        lists.new_releases = app_ids(categories.new_releases);
                        lists.coming_soon = app_ids(categories.coming_soon);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "the store's featured lists are unavailable");
                    }
                }
                match most_played {
                    Ok(most_played) => lists.most_played = most_played,
                    Err(error) => {
                        tracing::warn!(%error, "the most-played chart is unavailable");
                    }
                }
            }
        }
        Ok(lists)
    }
}

/// The term as it is sent to the store: trimmed, without invisible
/// characters, and of bounded length.
pub(crate) fn search_term(term: &str) -> Result<String> {
    let cleaned = text::clean(term, MAX_SEARCH_TERM_CHARS + 1);
    if cleaned.is_empty() {
        return Err(Error::InvalidInput("the search term is empty".to_owned()));
    }
    if cleaned.chars().count() > MAX_SEARCH_TERM_CHARS {
        return Err(Error::InvalidInput(format!(
            "the search term is longer than {MAX_SEARCH_TERM_CHARS} characters"
        )));
    }
    Ok(cleaned)
}

fn search_price(price: SearchPrice) -> Option<Price> {
    let final_cents = price.final_price?;
    let initial_cents = price.initial.unwrap_or(final_cents).max(final_cents);
    // Search results carry both prices but not the percentage.
    let discount_percent = if initial_cents > final_cents {
        let saved = (initial_cents - final_cents) as f64 / initial_cents as f64;
        (saved * 100.0).round() as u8
    } else {
        0
    };
    Some(Price {
        currency: text::currency_code(price.currency)?,
        initial_cents,
        final_cents,
        discount_percent,
        discount_ends_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_discount_is_derived_from_the_two_prices() {
        let price = |initial: Option<u64>, final_price: u64| {
            search_price(SearchPrice {
                currency: Some("USD".to_owned()),
                initial,
                final_price: Some(final_price),
            })
            .expect("price")
        };
        assert_eq!(price(Some(5999), 1799).discount_percent, 70);
        assert_eq!(price(Some(999), 999).discount_percent, 0);
        assert_eq!(price(None, 999).initial_cents, 999);
        // An "initial" below the final price is noise, not a negative discount.
        let odd = price(Some(500), 999);
        assert_eq!((odd.initial_cents, odd.discount_percent), (999, 0));
    }

    #[test]
    fn featured_lists_keep_apps_only_and_drop_repeats() {
        let category: FeaturedCategory = serde_json::from_value(serde_json::json!({
            "items": [
                {"id": 10, "type": 0},
                {"id": 99, "type": 1},
                {"id": 10, "type": 0},
                {"id": "20"},
                {"name": "no id"}
            ]
        }))
        .expect("category");
        assert_eq!(app_ids(Some(category)), [AppId(10), AppId(20)]);
        assert!(app_ids(None).is_empty());
    }
}
