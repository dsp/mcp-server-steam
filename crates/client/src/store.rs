//! Public store data: app details, search and the featured lists.
//!
//! Two hosts are involved. The Web API host serves the official, batched
//! `IStoreBrowseService/GetItems` and the charts; the store host serves
//! unofficial JSON endpoints that are rate limited per IP and may disappear
//! (Valve removed `appreviews` in October 2026). The official source is
//! always tried first, and each unofficial endpoint sits behind one method
//! here so that replacing it is a local change.

mod appdetails;
mod currency;
mod items;
mod tags;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use steam_mcp_core::model::{FeaturedLists, Price, Region, SearchHit, StoreApp};
use steam_mcp_core::ports::{Catalog, Clock, KeyValueCache};
use steam_mcp_core::{AppId, Error, Result};

use crate::de;
use crate::http::{ApiKey, Request, Upstream};
use crate::region::Locale;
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
    fallback_limit: usize,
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
            fallback_limit: DEFAULT_FALLBACK_LIMIT,
        }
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
    /// rate-limited per-app fallback; 0 disables the fallback.
    pub fn with_fallback_limit(mut self, limit: usize) -> Self {
        self.fallback_limit = limit;
        self
    }

    async fn items(
        &self,
        ids: &[AppId],
        locale: &Locale,
    ) -> Result<HashMap<AppId, items::StoreItem>> {
        let request = Request::get("/IStoreBrowseService/GetItems/v1/")
            .query("input_json", items::request(ids, locale).to_string())
            .key_header(KEY_HEADER, self.key.as_ref());
        let reply = self.api.send(&request).await?.success()?;
        let items = reply
            .json::<ItemsEnvelope>()?
            .response
            .ok_or_else(|| reply.unexpected("the answer has no usable `response` object"))?;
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
    ) -> Result<Option<appdetails::Entry>> {
        let request = Self::appdetails_request(id, locale, filters);
        let reply = self.store.send(&request).await?.success()?;
        Ok(appdetails::parse(reply.json()?).remove(&id.to_string()))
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
            .and_then(|entry| entry.into_app(id)))
    }

    async fn app_details_many(
        &self,
        ids: &[AppId],
        locale: &Locale,
    ) -> Vec<Result<Option<StoreApp>>> {
        let lookups: Vec<_> = ids.iter().map(|id| self.app_details(*id, locale)).collect();
        stream::iter(lookups)
            .buffer_unordered(FALLBACK_CONCURRENCY)
            .collect()
            .await
    }

    /// The ISO currency code for prices in the locale's country.
    ///
    /// `priced` must be an app that has a price there; it is what the store
    /// is asked about when the country's currency is not known yet.
    async fn currency(&self, locale: &Locale, priced: AppId) -> String {
        match self.currencies.lookup(&locale.country) {
            Lookup::Use(code) => code,
            Lookup::Probe => {
                let confirmed = match self.appdetails(priced, locale, "price_overview").await {
                    Ok(entry) => entry.and_then(appdetails::Entry::currency),
                    Err(error) => {
                        tracing::debug!(
                            %error,
                            country = %locale.country,
                            "could not confirm the store currency; using the built-in table"
                        );
                        None
                    }
                };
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
        let request = Request::get("/ISteamChartsService/GetMostPlayedGames/v1/")
            .key_header(KEY_HEADER, self.key.as_ref());
        let reply = self.api.send(&request).await?.success()?;
        let mut ranks = reply
            .json::<ChartsEnvelope>()?
            .response
            .ok_or_else(|| reply.unexpected("the answer has no usable `response` object"))?
            .ranks;
        ranks.sort_by_key(|rank| rank.rank.unwrap_or(u64::MAX));
        Ok(unique(ranks.into_iter().filter_map(|rank| rank.appid)))
    }
}

/// App ids in first-seen order, without repeats.
fn unique(ids: impl IntoIterator<Item = u32>) -> Vec<AppId> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| seen.insert(*id))
        .map(AppId)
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
impl Catalog for SteamStore {
    /// Order of work: `GetItems` in batches; the per-app fallback for
    /// batches that failed and for ids `GetItems` did not mention at all;
    /// then tag names and the currency for whatever `GetItems` returned.
    ///
    /// An id that `GetItems` explicitly reports as unknown is not retried
    /// through the fallback: the official source has answered. Apps that
    /// came from the fallback have no tags, review summary or Deck rating,
    /// because that endpoint does not carry them.
    async fn apps(&self, ids: &[AppId], region: &Region) -> Result<Vec<StoreApp>> {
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

        let mut found = Vec::new();
        let mut unmentioned = Vec::new();
        let mut failed = Vec::new();
        let mut failure = None;
        for batch in batches {
            match batch.answer {
                Ok(mut items) => {
                    for id in batch.asked {
                        match items.remove(id) {
                            Some(item) if item.is_usable() => found.push((*id, item)),
                            Some(_) => {}
                            None => unmentioned.push(*id),
                        }
                    }
                }
                Err(error) => {
                    failed.extend_from_slice(batch.asked);
                    failure.get_or_insert(error);
                }
            }
        }

        let mut apps = Vec::with_capacity(ids.len());
        if let Some(error) = failure {
            if failed.len() > self.fallback_limit {
                return Err(error);
            }
            tracing::warn!(
                %error,
                apps = failed.len(),
                "GetItems failed; using the per-app store endpoint instead"
            );
            for fallback in self.app_details_many(&failed, &locale).await {
                match fallback {
                    Ok(app) => apps.extend(app),
                    Err(fallback_error) => {
                        tracing::warn!(error = %fallback_error, "the per-app store endpoint failed too");
                        // The primary source's failure is the one to report.
                        return Err(error);
                    }
                }
            }
        }

        // Best effort: the official source did answer, it just left these
        // out, so a failure here means "still unknown", not an error.
        let budget = self.fallback_limit.saturating_sub(failed.len());
        unmentioned.truncate(budget);
        for extra in self.app_details_many(&unmentioned, &locale).await {
            match extra {
                Ok(app) => apps.extend(app),
                Err(error) => tracing::debug!(%error, "per-app lookup of an unlisted app failed"),
            }
        }

        if !found.is_empty() {
            let tag_names = self.tags.names(&locale.language).await?;
            let currency = match found.iter().find(|(_, item)| item.has_price()) {
                Some((priced, _)) => Some(self.currency(&locale, *priced).await),
                None => None,
            };
            apps.extend(
                found
                    .into_iter()
                    .map(|(id, item)| item.into_app(id, &tag_names, currency.as_deref())),
            );
        }
        Ok(apps)
    }

    async fn search(&self, term: &str, region: &Region, limit: usize) -> Result<Vec<SearchHit>> {
        let locale = Locale::new(region)?;
        let term = term.trim();
        if term.is_empty() {
            return Err(Error::InvalidInput("the search term is empty".to_owned()));
        }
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
                    name: item.name.filter(|name| !name.is_empty())?,
                    price: item.price.and_then(search_price),
                })
            })
            .take(limit)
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
        currency: price.currency.filter(|code| !code.is_empty())?,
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
