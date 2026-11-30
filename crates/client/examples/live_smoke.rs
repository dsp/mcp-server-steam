//! Calls every upstream endpoint once against the real services and prints
//! what came back.
//!
//! The Steam Web API response shapes this crate parses could not be checked
//! live when it was written. Run this with a real key to confirm them:
//!
//! ```text
//! STEAM_API_KEY=... STEAM_ID=7656119... cargo run -p steam-mcp-client --example live_smoke
//! ```
//!
//! Optional: `ITAD_API_KEY` (price history), `STEAM_VANITY` (a custom URL
//! name to resolve), `STEAM_COUNTRY` (default `US`) and `SMOKE_VERBOSE=1`
//! (log every request; keys are never logged).
//!
//! The uncached clients are used on purpose, so each line below is one
//! real answer from upstream. Nothing is written anywhere.

use std::fmt::Debug;
use std::sync::Arc;

use steam_mcp_client::{
    ApiKey, BaseUrls, HttpConfig, IsThereAnyDeal, RateLimit, SteamStore, SteamWebApi, Upstream,
};
use steam_mcp_core::model::{Region, StoreApp};
use steam_mcp_core::ports::{Catalog, PlayerData, PriceHistoryProvider};
use steam_mcp_core::{AppId, Result, SteamId};

/// Portal 2 (paid, old), Cyberpunk 2077 (often discounted), Team Fortress 2
/// (free) and an id that does not exist.
const SAMPLE_APPS: [AppId; 4] = [AppId(620), AppId(1_091_500), AppId(440), AppId(999_999_999)];

/// Prints one result and reports whether it was a success.
fn report<T: Debug>(what: &str, outcome: Result<T>, show: impl FnOnce(&T) -> String) -> bool {
    match outcome {
        Ok(value) => {
            println!("ok    {what}: {}", show(&value));
            true
        }
        Err(error) => {
            println!("FAIL  {what}: {error}");
            false
        }
    }
}

fn describe(app: &StoreApp) -> String {
    let price = match &app.price {
        Some(price) => format!(
            "{} {}.{:02} (-{}%, ends {:?})",
            price.currency,
            price.final_cents / 100,
            price.final_cents % 100,
            price.discount_percent,
            price.discount_ends_at
        ),
        None if app.is_free => "free".to_owned(),
        None => "no price".to_owned(),
    };
    format!(
        "\n        {} [{}] {:?} | {price} | reviews {:?} | deck {:?} | released {:?} | tags {:?} | features {:?}",
        app.name,
        app.app_id,
        app.kind,
        app.reviews.as_ref().map(|reviews| (
            reviews.positive,
            reviews.negative,
            reviews.label.clone()
        )),
        app.deck,
        app.release.date,
        app.tags.iter().take(5).collect::<Vec<_>>(),
        app.features.iter().take(4).collect::<Vec<_>>(),
    )
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("SMOKE_VERBOSE").is_some() {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .init();
    }

    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let steam_key = env("STEAM_API_KEY").and_then(ApiKey::new);
    let user: Option<SteamId> = match env("STEAM_ID") {
        Some(id) => Some(
            id.trim()
                .parse()
                .map_err(|_| "STEAM_ID is not a steamid64")?,
        ),
        None => None,
    };
    let region = Region {
        country: env("STEAM_COUNTRY").unwrap_or_else(|| "US".to_owned()),
        language: "english".to_owned(),
    };

    let urls = BaseUrls::default();
    let http = HttpConfig::default();
    let web_api = Arc::new(Upstream::new(
        "Steam Web API",
        urls.steam_web_api,
        RateLimit::STEAM_WEB_API,
        &http,
    )?);
    let store_host = Arc::new(Upstream::new(
        "Steam store",
        urls.steam_store,
        RateLimit::STEAM_STORE,
        &http,
    )?);
    let players = SteamWebApi::new(web_api.clone(), steam_key.clone());
    let store = SteamStore::new(web_api, store_host, steam_key.clone());

    let mut failures = 0;
    let mut check = |passed: bool| failures += usize::from(!passed);

    println!("== Steam Web API (per account) ==");
    match (steam_key.is_some(), user) {
        (true, Some(user)) => {
            check(report(
                "GetPlayerSummaries",
                players.player_summary(user).await,
                |summary| {
                    format!(
                        "{} | {:?} | created {:?} | country {:?}",
                        summary.persona_name,
                        summary.visibility,
                        summary.created_at,
                        summary.country
                    )
                },
            ));

            let library = players.owned_games(user).await;
            let most_played = library
                .as_ref()
                .ok()
                .and_then(|games| games.iter().max_by_key(|game| game.playtime_minutes))
                .map(|game| game.app_id);
            check(report("GetOwnedGames", library, |games| {
                let mut top: Vec<_> = games.iter().collect();
                top.sort_by_key(|game| std::cmp::Reverse(game.playtime_minutes));
                format!(
                    "{} games, {} played, {} with deck time; top: {:?}",
                    games.len(),
                    games.iter().filter(|game| game.is_played()).count(),
                    games
                        .iter()
                        .filter(|game| game.playtime_deck_minutes > 0)
                        .count(),
                    top.iter()
                        .take(3)
                        .map(|game| (&game.name, game.playtime_minutes, game.last_played))
                        .collect::<Vec<_>>()
                )
            }));

            check(report(
                "GetRecentlyPlayedGames",
                players.recently_played(user).await,
                |games| {
                    format!(
                        "{} games: {:?}",
                        games.len(),
                        games
                            .iter()
                            .take(3)
                            .map(|game| (&game.name, game.playtime_2weeks_minutes))
                            .collect::<Vec<_>>()
                    )
                },
            ));

            check(report(
                "GetWishlist",
                players.wishlist(user).await,
                |items| format!("{} items, first: {:?}", items.len(), items.first()),
            ));

            let app = most_played.unwrap_or(SAMPLE_APPS[0]);
            check(report(
                &format!("GetPlayerAchievements (app {app})"),
                players.achievements(user, app).await,
                |progress| format!("{progress:?}"),
            ));
        }
        _ => println!("skip  set STEAM_API_KEY and STEAM_ID to test the per-account methods"),
    }
    match (steam_key.is_some(), env("STEAM_VANITY")) {
        (true, Some(name)) => {
            check(report(
                "ResolveVanityURL",
                players.resolve_vanity(&name).await,
                |id| format!("{id:?}"),
            ));
        }
        _ => println!("skip  set STEAM_API_KEY and STEAM_VANITY to test ResolveVanityURL"),
    }

    println!("== Store ({}) ==", region.country);
    check(report(
        "GetItems (+ tag list, currency probe)",
        store.apps(&SAMPLE_APPS, &region).await,
        |answer| {
            format!(
                "{} of {} apps ({} without a page, {} not loaded){}",
                answer.found.len(),
                SAMPLE_APPS.len(),
                answer.missing.len(),
                answer.unresolved.len(),
                answer
                    .found
                    .iter()
                    .map(|page| describe(&page.app))
                    .collect::<String>()
            )
        },
    ));
    check(report(
        "storesearch \"portal\"",
        store.search("portal", &region, 5).await,
        |hits| {
            format!(
                "{:?}",
                hits.iter()
                    .map(|hit| (
                        &hit.name,
                        hit.app_id.0,
                        hit.price.as_ref().map(|p| p.final_cents)
                    ))
                    .collect::<Vec<_>>()
            )
        },
    ));
    check(report(
        "featuredcategories + GetMostPlayedGames",
        store.featured(&region).await,
        |lists| {
            format!(
                "specials {}, top sellers {}, new {}, coming soon {}, most played {} (an empty \
                 list means that source failed; run with SMOKE_VERBOSE=1)",
                lists.specials.len(),
                lists.top_sellers.len(),
                lists.new_releases.len(),
                lists.coming_soon.len(),
                lists.most_played.len()
            )
        },
    ));

    println!("== IsThereAnyDeal ==");
    match env("ITAD_API_KEY").and_then(ApiKey::new) {
        Some(key) => {
            let itad = Arc::new(Upstream::new(
                "IsThereAnyDeal",
                urls.itad,
                RateLimit::ITAD,
                &http,
            )?);
            check(report(
                "lookup + overview (app 1091500)",
                IsThereAnyDeal::new(itad, key)
                    .price_history(SAMPLE_APPS[1], &region)
                    .await,
                |history| format!("{history:#?}"),
            ));
        }
        None => println!("skip  set ITAD_API_KEY to test price history"),
    }

    if failures > 0 {
        return Err(format!("{failures} check(s) failed").into());
    }
    println!("all checks passed");
    Ok(())
}
