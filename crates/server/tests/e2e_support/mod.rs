//! Support for `e2e.rs`: a scriptable fake of Steam and IsThereAnyDeal on
//! one local mock server, and the real composition on top of it.
//!
//! Nothing is stubbed below the HTTP boundary. The backend is what the
//! binary builds (`bootstrap::build_services_with`, from a configuration
//! that went through the command line parser): the real `steam-mcp-client`
//! talks to the mock server, the real `steam-mcp-storage` writes a SQLite
//! file in a temp dir, and the real `SteamAdvisor` sits on both. The only
//! things replaced are where the upstreams live, the clock, and, unless a
//! test asks for [`Pace::Production`], how long a retry waits. The rate
//! limits are the production ones except under [`Pace::Unthrottled`].
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use clap::Parser;
use mcp_server_steam::bootstrap::{self, Backend, Overrides};
use mcp_server_steam::stdio::serve_transport;
use mcp_server_steam::{Cli, Config, Identity, Services, SteamMcpServer};
use rmcp::ClientServiceExt;
use serde_json::{Value, json};
use steam_mcp_client::{BaseUrls, HttpConfig, RateLimit, RateLimits, RetryPolicy, Url};
use steam_mcp_core::SteamId;
use steam_mcp_core::advisor::Advisor;
use steam_mcp_core::testing::FixedClock;
use steam_mcp_storage::{SqliteCache, SqliteMemoryStore};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common::{Client, TestClient, modern};

pub const STEAM_KEY: &str = "0123456789ABCDEF0123456789ABCDEF";
pub const ITAD_KEY: &str = "itad-secret-5f2c9a7e41";
pub const USER: u64 = 76_561_197_960_287_930;
pub const ITAD_GAME: &str = "018d937f-21e1-728e-86d7-9acb3c59f2bb";

/// 2026-11-29T12:00:00Z, the day the fixtures were captured.
pub const NOW: i64 = 1_795_953_600;

// Paths, as the client requests them.
pub const SUMMARIES: &str = "/ISteamUser/GetPlayerSummaries/v2/";
pub const OWNED: &str = "/IPlayerService/GetOwnedGames/v1/";
pub const RECENT: &str = "/IPlayerService/GetRecentlyPlayedGames/v1/";
pub const WISHLIST: &str = "/IWishlistService/GetWishlist/v1/";
pub const ACHIEVEMENTS: &str = "/ISteamUserStats/GetPlayerAchievements/v1/";
pub const VANITY: &str = "/ISteamUser/ResolveVanityURL/v1/";
pub const GET_ITEMS: &str = "/IStoreBrowseService/GetItems/v1/";
pub const TAG_LIST: &str = "/IStoreService/GetTagList/v1/";
pub const MOST_PLAYED: &str = "/ISteamChartsService/GetMostPlayedGames/v1/";
pub const APPDETAILS: &str = "/api/appdetails";
pub const SEARCH: &str = "/api/storesearch/";
pub const FEATURED: &str = "/api/featuredcategories";
pub const ITAD_LOOKUP: &str = "/lookup/id/shop/61/v1";
pub const ITAD_OVERVIEW: &str = "/games/overview/v2";

/// Paths served by `api.steampowered.com` in production.
pub const WEB_API_PATHS: &[&str] = &[
    SUMMARIES,
    OWNED,
    RECENT,
    WISHLIST,
    ACHIEVEMENTS,
    VANITY,
    GET_ITEMS,
    TAG_LIST,
    MOST_PLAYED,
];

/// Paths served by `store.steampowered.com` in production.
pub const STORE_PATHS: &[&str] = &[APPDETAILS, SEARCH, FEATURED];

/// The tag dictionary of the fake store.
pub const TAGS: &[(u32, &str)] = &[
    (1, "Roguelike"),
    (2, "RPG"),
    (3, "Puzzle"),
    (4, "Horror"),
    (5, "Co-op"),
    (6, "Strategy"),
    (7, "Souls-like"),
    (8, "Farming Sim"),
    (9, "Platformer"),
    (10, "Metroidvania"),
    (11, "City Builder"),
    (12, "FPS"),
    (13, "Open World"),
    (14, "Visual Novel"),
    (15, "Racing"),
    (16, "Deckbuilder"),
    (17, "Survival"),
    (18, "Stealth"),
    (19, "Pixel Graphics"),
    (20, "Story Rich"),
    (21, "Singleplayer"),
    (22, "Great Soundtrack"),
    (23, "Difficult"),
    (24, "Relaxing"),
];

/// Reads a fixture of the client crate (`crates/client/tests/fixtures`).
pub fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../client/tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("cannot read fixture {}: {err}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("fixture {} is not JSON: {err}", path.display()))
}

/// One game of the fake account's library.
#[derive(Debug, Clone)]
pub struct Owned {
    pub app: u32,
    pub name: String,
    pub minutes: u32,
    pub minutes_2weeks: u32,
    pub last_played: i64,
}

/// What the fake Steam knows and how it misbehaves. Tests mutate it
/// through [`Upstreams::edit`] at any time.
pub struct World {
    pub persona: String,
    /// `loccountrycode` of the profile.
    pub profile_country: Option<String>,
    /// `None` is a hidden library: `{"response":{}}`.
    pub library: Option<Vec<Owned>>,
    pub wishlist: Vec<u32>,
    /// `GetItems` entries by app id; ids not listed are synthesized when
    /// `synthesize` is on and reported with `success: 42` otherwise.
    pub items: BTreeMap<u32, Value>,
    pub synthesize: bool,
    /// Ids `GetItems` leaves out of its answer entirely.
    pub unmentioned: BTreeSet<u32>,
    /// `appdetails` data objects by app id. Ids not listed are synthesized
    /// when `synthesize` is on and `{"success": false}` otherwise.
    pub appdetails: BTreeMap<u32, Value>,
    /// Ids `appdetails` reports as `{"success": false}`.
    pub appdetails_unknown: BTreeSet<u32>,
    /// Status forced on every request to a path (e.g. 503), until removed.
    pub broken: BTreeMap<&'static str, u16>,
    /// ISO currency per upper-case country; USD when absent.
    pub currencies: BTreeMap<String, String>,
    pub vanity: BTreeMap<String, u64>,
    /// Search results by lower-case term; the Portal fixture otherwise.
    pub searches: BTreeMap<String, Value>,
    pub featured: Value,
    pub most_played: Vec<u32>,
    /// Steam app ids IsThereAnyDeal tracks.
    pub itad_known: BTreeSet<u32>,
}

impl Default for World {
    fn default() -> Self {
        World {
            persona: "Robin".to_owned(),
            profile_country: Some("US".to_owned()),
            library: Some(Vec::new()),
            wishlist: Vec::new(),
            items: BTreeMap::new(),
            synthesize: true,
            unmentioned: BTreeSet::new(),
            appdetails: BTreeMap::new(),
            appdetails_unknown: BTreeSet::new(),
            broken: BTreeMap::new(),
            currencies: BTreeMap::from([
                ("DE".to_owned(), "EUR".to_owned()),
                ("JP".to_owned(), "JPY".to_owned()),
                ("GB".to_owned(), "GBP".to_owned()),
            ]),
            vanity: BTreeMap::new(),
            searches: BTreeMap::new(),
            featured: fixture("featuredcategories.json"),
            most_played: vec![730, 570],
            itad_known: BTreeSet::new(),
        }
    }
}

impl World {
    /// A library of `count` games, ids `first..first + count`. Seven in ten
    /// are played, with playtime falling off like a real library; the rest
    /// are backlog.
    pub fn with_library(mut self, first: u32, count: u32) -> Self {
        let games = (0..count)
            .map(|index| {
                let app = first + index;
                let played = index % 10 < 7;
                let minutes = if played { 30 + 60_000 / (index + 1) } else { 0 };
                Owned {
                    app,
                    name: format!("Game {app}"),
                    minutes,
                    minutes_2weeks: if index < 3 { 120 } else { 0 },
                    last_played: if played {
                        NOW - i64::from(index) * 86_400
                    } else {
                        0
                    },
                }
            })
            .collect();
        self.library = Some(games);
        self
    }

    pub fn currency(&self, country: &str) -> String {
        self.currencies
            .get(&country.to_ascii_uppercase())
            .cloned()
            .unwrap_or_else(|| "USD".to_owned())
    }
}

/// A plausible `GetItems` entry for any app id, deterministic in the id.
pub fn synthetic_item(app: u32) -> Value {
    let pool = TAGS.len() as u32;
    let tags: Vec<Value> = (0..6u32)
        .map(|rank| {
            let tag = TAGS[((app.wrapping_mul(7) + rank * (1 + app % 5)) % pool) as usize].0;
            json!({ "tagid": tag, "weight": 1000 - rank * 120 })
        })
        .collect();
    let base = [999u64, 1499, 1999, 2999, 3999, 5999][(app % 6) as usize];
    let discount = if app.is_multiple_of(4) { 50u64 } else { 0 };
    let mut option = json!({
        "packageid": app,
        "final_price_in_cents": (base * (100 - discount) / 100).to_string(),
        "formatted_final_price": "n/a",
    });
    if discount > 0 {
        option["original_price_in_cents"] = json!(base.to_string());
        option["discount_pct"] = json!(discount);
        option["active_discounts"] =
            json!([{ "discount_amount": "1", "discount_end_date": NOW + 3 * 86_400 }]);
    }
    json!({
        "item_type": 0,
        "id": app,
        "appid": app,
        "success": 1,
        "visible": true,
        "name": format!("Game {app}"),
        "type": 0,
        "tags": tags,
        "categories": {
            "supported_player_categoryids": [2],
            "feature_categoryids": [22],
            "controller_categoryids": [28]
        },
        "reviews": { "summary_filtered": {
            "review_count": 200 + (app % 50) * 400,
            "percent_positive": 60 + app % 39,
            "review_score": 8,
            "review_score_label": "Very Positive"
        }},
        "basic_info": {
            "short_description": format!("Synthetic store page of app {app}."),
            "publishers": [{ "name": format!("Publisher {}", app % 17) }],
            "developers": [{ "name": format!("Studio {}", app % 23) }]
        },
        "release": { "steam_release_date": 1_400_000_000 + i64::from(app % 3000) * 86_400 },
        "platforms": {
            "windows": true,
            "mac": app.is_multiple_of(3),
            "steamos_linux": app.is_multiple_of(2),
            "steam_deck_compat_category": app % 4
        },
        "best_purchase_option": option,
        "assets": { "asset_url_format": format!("steam/apps/{app}/${{FILENAME}}?t=1"), "header": "header.jpg" }
    })
}

/// A plausible `appdetails` data object for any app id.
pub fn synthetic_appdetails(app: u32, currency: &str) -> Value {
    json!({
        "type": "game",
        "name": format!("Game {app}"),
        "steam_appid": app,
        "is_free": false,
        "short_description": format!("Synthetic appdetails page of app {app}."),
        "header_image": format!("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{app}/header.jpg"),
        "developers": [format!("Studio {}", app % 23)],
        "publishers": [format!("Publisher {}", app % 17)],
        "price_overview": { "currency": currency, "initial": 1999, "final": 1999, "discount_percent": 0 },
        "platforms": { "windows": true, "mac": false, "linux": false },
        "metacritic": { "score": 80 },
        "categories": [{ "id": 2, "description": "Single-player" }],
        "genres": [{ "id": "3", "description": "RPG" }],
        "release_date": { "coming_soon": false, "date": "Dec 9, 2020" }
    })
}

struct Dispatcher {
    world: Arc<Mutex<World>>,
}

fn query(request: &Request, name: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

impl Dispatcher {
    fn owned(world: &World, with_names: bool) -> Value {
        let Some(library) = &world.library else {
            return json!({ "response": {} });
        };
        let games: Vec<Value> = library
            .iter()
            .map(|game| {
                let mut entry = json!({
                    "appid": game.app,
                    "playtime_forever": game.minutes,
                    "playtime_deck_forever": 0,
                    "rtime_last_played": game.last_played,
                });
                if with_names {
                    entry["name"] = json!(game.name);
                }
                if game.minutes_2weeks > 0 {
                    entry["playtime_2weeks"] = json!(game.minutes_2weeks);
                }
                entry
            })
            .collect();
        json!({ "response": { "game_count": games.len(), "games": games } })
    }

    fn items(world: &World, request: &Request) -> ResponseTemplate {
        let input: Value = query(request, "input_json")
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let ids: Vec<u32> = input["ids"]
            .as_array()
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id["appid"].as_u64())
                    .map(|id| id as u32)
                    .collect()
            })
            .unwrap_or_default();
        let store_items: Vec<Value> = ids
            .into_iter()
            .filter(|id| !world.unmentioned.contains(id))
            .map(|id| match world.items.get(&id) {
                Some(item) => item.clone(),
                None if world.synthesize => synthetic_item(id),
                None => json!({ "item_type": 0, "id": id, "appid": id, "success": 42 }),
            })
            .collect();
        ok(json!({ "response": { "store_items": store_items } }))
    }

    fn appdetails(world: &World, request: &Request) -> ResponseTemplate {
        let country = query(request, "cc").unwrap_or_else(|| "us".to_owned());
        let currency = world.currency(&country);
        let filters = query(request, "filters").unwrap_or_default();
        let mut body = serde_json::Map::new();
        for id in query(request, "appids")
            .unwrap_or_default()
            .split(',')
            .filter_map(|id| id.parse::<u32>().ok())
        {
            let data = match world.appdetails.get(&id) {
                _ if world.appdetails_unknown.contains(&id) => None,
                Some(data) => Some(data.clone()),
                None if world.synthesize => Some(synthetic_appdetails(id, &currency)),
                None => None,
            };
            let entry = match data {
                Some(data) if filters == "price_overview" => {
                    json!({ "success": true, "data": { "price_overview": data["price_overview"] } })
                }
                Some(data) => json!({ "success": true, "data": data }),
                None => json!({ "success": false }),
            };
            body.insert(id.to_string(), entry);
        }
        ok(Value::Object(body))
    }

    fn itad_overview(world: &World, request: &Request) -> ResponseTemplate {
        let _ = world;
        let name = if query(request, "shops").is_some() {
            "synthetic/itad_overview_steam.json"
        } else {
            "synthetic/itad_overview_all_shops.json"
        };
        ok(fixture(name))
    }
}

impl Respond for Dispatcher {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let world = self.world.lock().unwrap_or_else(PoisonError::into_inner);
        let path = request.url.path();
        if let Some((_, status)) = world.broken.iter().find(|(broken, _)| **broken == path) {
            return ResponseTemplate::new(*status).set_body_string("upstream is down (test)");
        }
        match path {
            SUMMARIES => {
                let mut player = json!({
                    "steamid": USER.to_string(),
                    "communityvisibilitystate": 3,
                    "personaname": world.persona,
                    "profileurl": "https://steamcommunity.com/id/robin/",
                    "avatarfull": "https://avatars.steamstatic.com/x_full.jpg",
                    "timecreated": 1_063_407_589,
                });
                if let Some(country) = &world.profile_country {
                    player["loccountrycode"] = json!(country);
                }
                ok(json!({ "response": { "players": [player] } }))
            }
            OWNED => ok(Self::owned(
                &world,
                query(request, "include_appinfo").is_some(),
            )),
            RECENT => match &world.library {
                None => ok(json!({ "response": {} })),
                Some(library) => {
                    let games: Vec<Value> = library
                        .iter()
                        .filter(|game| game.minutes_2weeks > 0)
                        .map(|game| {
                            json!({
                                "appid": game.app,
                                "name": game.name,
                                "playtime_2weeks": game.minutes_2weeks,
                                "playtime_forever": game.minutes,
                            })
                        })
                        .collect();
                    ok(json!({ "response": { "total_count": games.len(), "games": games } }))
                }
            },
            WISHLIST => match &world.library {
                None => ok(json!({ "response": {} })),
                Some(_) if world.wishlist.is_empty() => ok(json!({ "response": {} })),
                Some(_) => {
                    let items: Vec<Value> = world
                        .wishlist
                        .iter()
                        .enumerate()
                        .map(|(rank, app)| {
                            json!({ "appid": app, "priority": rank + 1, "date_added": NOW - 86_400 * 30 })
                        })
                        .collect();
                    ok(json!({ "response": { "items": items } }))
                }
            },
            ACHIEVEMENTS => ok(fixture("synthetic/player_achievements.json")),
            VANITY => {
                let name = query(request, "vanityurl")
                    .unwrap_or_default()
                    .to_lowercase();
                match world.vanity.get(&name) {
                    Some(id) => {
                        ok(json!({ "response": { "steamid": id.to_string(), "success": 1 } }))
                    }
                    None => ok(json!({ "response": { "success": 42, "message": "No match" } })),
                }
            }
            GET_ITEMS => Self::items(&world, request),
            TAG_LIST => {
                let tags: Vec<Value> = TAGS
                    .iter()
                    .map(|(id, name)| json!({ "tagid": id, "name": name }))
                    .collect();
                ok(json!({ "response": { "version_hash": "0", "tags": tags } }))
            }
            MOST_PLAYED => {
                let ranks: Vec<Value> = world
                    .most_played
                    .iter()
                    .enumerate()
                    .map(|(rank, app)| json!({ "rank": rank + 1, "appid": app }))
                    .collect();
                ok(json!({ "response": { "rollup_date": NOW, "ranks": ranks } }))
            }
            APPDETAILS => Self::appdetails(&world, request),
            SEARCH => {
                let term = query(request, "term").unwrap_or_default().to_lowercase();
                ok(world
                    .searches
                    .get(&term)
                    .cloned()
                    .unwrap_or_else(|| fixture("storesearch_portal.json")))
            }
            FEATURED => ok(world.featured.clone()),
            ITAD_LOOKUP => {
                let asked: Vec<String> = serde_json::from_slice(&request.body).unwrap_or_default();
                let mut body = serde_json::Map::new();
                for key in asked {
                    let known = key
                        .strip_prefix("app/")
                        .and_then(|id| id.parse::<u32>().ok())
                        .is_some_and(|id| world.itad_known.contains(&id));
                    body.insert(key, if known { json!(ITAD_GAME) } else { Value::Null });
                }
                ok(Value::Object(body))
            }
            ITAD_OVERVIEW => Self::itad_overview(&world, request),
            other if other.starts_with("/tagdata/populartags/") => {
                ok(fixture("populartags_english_first25.json"))
            }
            _ => ResponseTemplate::new(404).set_body_string("no such endpoint in the fake"),
        }
    }
}

/// The fake upstreams: one mock server standing in for all three hosts.
pub struct Upstreams {
    pub server: MockServer,
    world: Arc<Mutex<World>>,
    /// How many recorded requests earlier [`Upstreams::drain`] calls returned.
    drained: AtomicUsize,
}

impl Upstreams {
    pub async fn start(world: World) -> Self {
        let server = MockServer::start().await;
        let world = Arc::new(Mutex::new(world));
        Mock::given(any())
            .respond_with(Dispatcher {
                world: world.clone(),
            })
            .mount(&server)
            .await;
        Upstreams {
            server,
            world,
            drained: AtomicUsize::new(0),
        }
    }

    pub fn edit(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes every upstream down (HTTP 503 on every path the clients use).
    pub fn take_down(&self) {
        let mut world = self.edit();
        for path in WEB_API_PATHS.iter().chain(STORE_PATHS) {
            world.broken.insert(path, 503);
        }
        world.broken.insert(ITAD_LOOKUP, 503);
        world.broken.insert(ITAD_OVERVIEW, 503);
    }

    /// Requests received so far, as path → count, and forgets them.
    pub async fn drain(&self) -> Traffic {
        let all = self
            .server
            .received_requests()
            .await
            .expect("request recording is on");
        let seen = self.drained.swap(all.len(), Ordering::SeqCst);
        let requests: Vec<Request> = all.into_iter().skip(seen).collect();
        let mut by_path = BTreeMap::new();
        for request in &requests {
            *by_path
                .entry(request.url.path().to_owned())
                .or_insert(0usize) += 1;
        }
        Traffic { by_path, requests }
    }
}

/// What the clients sent in one measured span.
pub struct Traffic {
    pub by_path: BTreeMap<String, usize>,
    pub requests: Vec<Request>,
}

impl Traffic {
    pub fn total(&self) -> usize {
        self.by_path.values().sum()
    }

    pub fn count(&self, path: &str) -> usize {
        self.by_path.get(path).copied().unwrap_or(0)
    }

    /// Requests to the hosts that are `api.steampowered.com` in production.
    pub fn web_api(&self) -> usize {
        WEB_API_PATHS.iter().map(|path| self.count(path)).sum()
    }

    /// Requests to the hosts that are `store.steampowered.com` in production.
    pub fn store(&self) -> usize {
        self.by_path
            .iter()
            .filter(|(path, _)| {
                STORE_PATHS.contains(&path.as_str()) || path.starts_with("/tagdata/")
            })
            .map(|(_, count)| count)
            .sum()
    }

    pub fn summary(&self) -> String {
        format!(
            "{} requests (web api {}, store {}): {:?}",
            self.total(),
            self.web_api(),
            self.store(),
            self.by_path
        )
    }
}

/// How patiently the Steam clients ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    /// One retry after 2 ms, so that a test of a failing upstream does not
    /// sit out real backoffs. Rate limits are the production ones.
    Brisk,
    /// The production retry policy and the production rate limits: what a
    /// request-count or a limiter assertion has to be measured against.
    Production,
    /// [`Pace::Brisk`] with the rate limits opened wide, for a test that
    /// plays weeks of calls in a moment and is not about request budgets.
    /// (The limiters run on real time, whatever the test clock says.)
    Unthrottled,
}

/// How to assemble a [`Rig`].
pub struct Setup {
    pub world: World,
    pub steam_key: bool,
    pub itad_key: bool,
    /// The operator's `--country`; `None` leaves the default in place.
    pub country: Option<&'static str>,
    pub pace: Pace,
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            world: World::default(),
            steam_key: true,
            itad_key: false,
            country: None,
            pace: Pace::Brisk,
        }
    }
}

/// The real composition over the fake upstreams.
pub struct Rig {
    pub steam: Upstreams,
    pub clock: Arc<FixedClock>,
    /// What `bootstrap::build_services_with` built.
    pub backend: Backend,
    pub advisor: Arc<dyn Advisor>,
    pub memories: Arc<SqliteMemoryStore>,
    pub cache: Arc<SqliteCache>,
    pub user: SteamId,
    data_dir: tempfile::TempDir,
}

impl Rig {
    pub async fn start(setup: Setup) -> Rig {
        let steam = Upstreams::start(setup.world).await;
        let data_dir = tempfile::tempdir().expect("temp dir");
        let clock = Arc::new(FixedClock::new(NOW));

        // The configuration comes in the way an operator gives it: options
        // on the command line, secrets in the environment.
        let mut args = vec![
            "mcp-server-steam".to_owned(),
            "--steam-id".to_owned(),
            USER.to_string(),
            "--data-dir".to_owned(),
            data_dir.path().to_str().expect("utf-8 path").to_owned(),
        ];
        if let Some(country) = setup.country {
            args.extend(["--country".to_owned(), country.to_owned()]);
        }
        let cli = Cli::try_parse_from(args).expect("command line");
        let (steam_key, itad_key) = (setup.steam_key, setup.itad_key);
        let env = move |name: &str| match name {
            "STEAM_API_KEY" if steam_key => Some(STEAM_KEY.to_owned()),
            "ITAD_API_KEY" if itad_key => Some(ITAD_KEY.to_owned()),
            _ => None,
        };
        let config = Config::resolve(cli, &env).expect("configuration");

        let base = Url::parse(&steam.server.uri()).expect("mock server URL");
        let http = match setup.pace {
            Pace::Production => None,
            Pace::Brisk | Pace::Unthrottled => Some(HttpConfig {
                retry: RetryPolicy {
                    max_attempts: 2,
                    base_delay: Duration::from_millis(2),
                    max_delay: Duration::from_millis(20),
                },
                ..HttpConfig::default()
            }),
        };
        let overrides = Overrides {
            base_urls: BaseUrls {
                steam_web_api: base.clone(),
                steam_store: base.clone(),
                itad: base,
            },
            clock: clock.clone(),
            http,
            rate_limits: (setup.pace == Pace::Unthrottled).then(|| {
                let open = RateLimit {
                    burst: 10_000,
                    per_second: 1_000.0,
                    max_concurrent: 8,
                    max_wait: Duration::from_secs(10),
                };
                RateLimits {
                    steam_web_api: open,
                    steam_store: open,
                    itad: open,
                    ..RateLimits::default()
                }
            }),
            ..Overrides::default()
        };
        let backend = bootstrap::build_services_with(&config, overrides)
            .await
            .expect("the backend builds");
        let user = backend.user.known().expect("the configured account");
        assert_eq!(user.to_string(), USER.to_string());
        Rig {
            steam,
            clock,
            advisor: backend.advisor.clone(),
            memories: backend.memory_store.clone(),
            cache: backend.cache.clone(),
            user,
            backend,
            data_dir,
        }
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.path().join("steam.db")
    }

    /// Bytes on disk of the database and its WAL.
    pub fn database_bytes(&self) -> u64 {
        ["steam.db", "steam.db-wal"]
            .iter()
            .filter_map(|name| std::fs::metadata(self.data_dir.path().join(name)).ok())
            .map(|meta| meta.len())
            .sum()
    }

    /// An in-process MCP client on the real server over this rig's advisor,
    /// acting as the configured user like the stdio transport does.
    pub async fn client(&self) -> Client {
        let server = SteamMcpServer::new(Services {
            advisor: self.advisor.clone(),
            identity: Identity::single_user(self.user),
            clock: self.clock.clone(),
        });
        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        tokio::spawn(serve_transport(server, server_io, CancellationToken::new()));
        TestClient::default()
            .serve_with_lifecycle(client_io, modern())
            .await
            .expect("the client discovers the server")
    }
}

/// Writes a transcript when `E2E_EVIDENCE_DIR` is set; a no-op otherwise.
pub fn evidence(name: &str, content: &str) {
    let Ok(dir) = std::env::var("E2E_EVIDENCE_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(dir.join(name), content);
    }
}
