//! Price history from IsThereAnyDeal (`api.isthereanydeal.com`).
//!
//! Steam itself exposes no price history, so "is this the lowest it has
//! been?" needs a tracker. The flow is the one the Augmented Steam server
//! uses in production, which is the best evidence available for these
//! paths: map the Steam app id to ITAD's game id, then ask for the price
//! overview twice, once restricted to the Steam shop and once across all
//! shops.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use steam_mcp_core::model::{PriceHistory, PricePoint, Region};
use steam_mcp_core::ports::PriceHistoryProvider;
use steam_mcp_core::{AppId, Result};

use crate::de;
use crate::http::{ApiKey, Request, Upstream};
use crate::region::Locale;
use crate::text;

/// ITAD's id for the Steam shop.
const STEAM_SHOP: u64 = 61;

/// ITAD accepts its key in this header as an alternative to the `key`
/// query parameter. The header is used so that the key never becomes part
/// of a URL, where proxies and access logs would record it.
const KEY_HEADER: &str = "itad-api-key";

/// [`PriceHistoryProvider`] backed by IsThereAnyDeal.
///
/// The key is required, so this type only exists when one is configured.
#[derive(Debug)]
pub struct IsThereAnyDeal {
    api: Arc<Upstream>,
    key: ApiKey,
}

#[derive(Deserialize)]
struct Overview {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    prices: Vec<GamePrices>,
}

#[derive(Deserialize)]
struct GamePrices {
    #[serde(default, deserialize_with = "de::opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de::lenient")]
    current: Option<Deal>,
    #[serde(default, deserialize_with = "de::lenient")]
    lowest: Option<Deal>,
}

#[derive(Deserialize)]
struct Deal {
    #[serde(default, deserialize_with = "de::lenient")]
    shop: Option<Shop>,
    #[serde(default, deserialize_with = "de::lenient")]
    price: Option<Money>,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    cut: u64,
    #[serde(default, deserialize_with = "de::opt_string")]
    timestamp: Option<String>,
}

#[derive(Deserialize)]
struct Shop {
    #[serde(default, deserialize_with = "de::opt_u64")]
    id: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct Money {
    /// The amount in minor units; ITAD also sends a float `amount`, which
    /// is ignored so that no rounding happens here.
    #[serde(default, rename = "amountInt", deserialize_with = "de::opt_u64")]
    amount_int: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    currency: Option<String>,
}

impl Deal {
    fn shop_id(&self) -> Option<u64> {
        self.shop.as_ref().and_then(|shop| shop.id)
    }

    fn into_point(self) -> Option<PricePoint> {
        let price = self.price?;
        Some(PricePoint {
            currency: text::currency_code(price.currency)?,
            cents: price.amount_int?,
            discount_percent: u8::try_from(self.cut.min(100)).unwrap_or(100),
            at: self
                .timestamp
                .and_then(|text| text.parse::<jiff::Timestamp>().ok())
                .map(jiff::Timestamp::as_second),
            shop: text::clean_opt(self.shop.and_then(|shop| shop.name), text::MAX_LABEL_CHARS)?,
        })
    }
}

impl IsThereAnyDeal {
    pub fn new(api: Arc<Upstream>, key: ApiKey) -> Self {
        IsThereAnyDeal { api, key }
    }

    /// Every call here is a lookup sent as a POST: identical ones in
    /// flight at the same time share one answer.
    fn post(&self, path: &str, body: serde_json::Value) -> Request {
        Request::post(path)
            .key_header(KEY_HEADER, Some(&self.key))
            .json(body)
            .idempotent()
    }

    /// ITAD's game id for a Steam app, or `None` when ITAD does not track it.
    async fn game_id(&self, app: AppId) -> Result<Option<String>> {
        let shop_key = format!("app/{app}");
        let request = self.post(
            &format!("/lookup/id/shop/{STEAM_SHOP}/v1"),
            json!([shop_key]),
        );
        let reply = self.api.send(&request).await?.success()?;
        let mut ids: HashMap<String, serde_json::Value> = reply.json()?;
        Ok(match ids.remove(&shop_key) {
            Some(serde_json::Value::String(id)) if !id.is_empty() => Some(id),
            _ => None,
        })
    }

    /// Current best price and historic low for one game, optionally limited
    /// to the Steam shop.
    async fn overview(
        &self,
        game: &str,
        locale: &Locale,
        steam_only: bool,
    ) -> Result<Option<GamePrices>> {
        let mut request = self
            .post("/games/overview/v2", json!([game]))
            .query("country", locale.country.clone())
            // Exclude coupon/voucher-only prices: the model cannot tell users
            // which code to type, so only normal store prices are quoted.
            .query("vouchers", "false");
        if steam_only {
            request = request.query("shops", STEAM_SHOP.to_string());
        }
        let overview: Overview = self.api.send(&request).await?.success()?.json()?;
        Ok(overview
            .prices
            .into_iter()
            .find(|prices| prices.id.as_deref() == Some(game)))
    }
}

#[async_trait]
impl PriceHistoryProvider for IsThereAnyDeal {
    async fn price_history(&self, app: AppId, region: &Region) -> Result<Option<PriceHistory>> {
        let locale = Locale::new(region)?;
        let Some(game) = self.game_id(app).await? else {
            return Ok(None);
        };
        let (on_steam, anywhere) = tokio::try_join!(
            self.overview(&game, &locale, true),
            self.overview(&game, &locale, false),
        )?;

        let (steam_now, steam_low) = match on_steam {
            Some(prices) => (prices.current, prices.lowest),
            None => (None, None),
        };
        let (best_now, all_time_low) = match anywhere {
            Some(prices) => (prices.current, prices.lowest),
            None => (None, None),
        };

        // "Elsewhere" must be a different shop and, when Steam's own price
        // is known, strictly cheaper in the same currency. A tie is not a
        // reason to send someone to another shop.
        let steam_now = steam_now.and_then(Deal::into_point);
        let best_current_elsewhere = best_now
            .filter(|deal| deal.shop_id() != Some(STEAM_SHOP))
            .and_then(Deal::into_point)
            .filter(|best| match &steam_now {
                Some(steam) => steam.currency == best.currency && best.cents < steam.cents,
                None => true,
            });

        Ok(Some(PriceHistory {
            steam_low: steam_low
                .filter(|deal| deal.shop_id() == Some(STEAM_SHOP))
                .and_then(Deal::into_point),
            all_time_low: all_time_low.and_then(Deal::into_point),
            best_current_elsewhere,
        }))
    }
}
