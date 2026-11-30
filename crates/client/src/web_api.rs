//! Per-account data from the Steam Web API (`api.steampowered.com`).
//!
//! # Privacy
//!
//! Steam does not answer "this is private" for most methods. It answers
//! HTTP 200 with an empty `response` object, which is also what an account
//! with nothing to show can look like. The MCP layer must be able to tell a
//! user "your game details are private, here is how to change that" rather
//! than "you own nothing", so this module resolves the ambiguity as follows:
//!
//! - **Owned games.** A `games` list or a `game_count` (even `0`) means the
//!   library is visible. A completely empty object means it is hidden, which
//!   is reported as [`Error::PrivateProfile`] once the profile summary has
//!   confirmed that the account exists at all. The summary's visibility flag
//!   is not consulted beyond that: it describes the profile page, and a
//!   profile can be public while its "game details" section is not.
//! - **Recently played and wishlist.** An empty object is ambiguous between
//!   "hidden" and "nothing played lately" / "empty wishlist", both of which
//!   are common. Both lists are governed by the same "game details" setting
//!   as the library, so the library is probed: hidden library means
//!   [`Error::PrivateProfile`], visible library means the list is truly empty.
//! - **Achievements.** Steam does say so here: HTTP 403 with
//!   `"Profile is not public"` in the body.
//!
//! Resolving that ambiguity costs extra requests (the library probe, the
//! summary). Their answers ("this library is hidden", "this account
//! exists") are remembered per account for a minute, in process memory
//! only, so that a private profile costs those requests once and not on
//! every tool call.
//!
//! None of these response shapes could be checked against the live service
//! when this was written; `examples/live_smoke.rs` exists to confirm them.
//!
//! # Telling failures apart
//!
//! A lookup that found nothing is `Ok(None)` (or [`Error::NotFound`] for
//! an account id); it never comes back as an error that could also mean
//! an outage. The errors mean:
//!
//! | Error | Meaning |
//! |---|---|
//! | [`Error::Upstream`] with `status: None` | Steam was not reached at all: no network, DNS, a timeout ([`crate::http::unreachable`]) |
//! | [`Error::Upstream`] with a status | Steam answered with a failure or with something unusable |
//! | [`Error::RateLimited`] | Steam said 429, or this server's own queue was too long ([`crate::http::throttled_by_own_queue`]) |
//! | [`Error::Unauthorized`] | Steam rejected the API key |
//! | [`Error::NotConfigured`] | there is no API key |
//! | [`Error::InvalidInput`] | the argument can never work |

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use steam_mcp_core::model::{
    AchievementProgress, OwnedGame, PlayerSummary, ProfileVisibility, WishlistItem,
};
use steam_mcp_core::ports::PlayerData;
use steam_mcp_core::{AppId, Error, Result, SteamId};
use tokio::time::Instant;

use crate::de;
use crate::http::{ApiKey, Reply, Request, Upstream};
use crate::text;

/// Valve documents this header as an alternative to the `key` query
/// parameter. It is used for every Web API call so the key never becomes
/// part of a URL.
pub(crate) const KEY_HEADER: &str = "x-webapi-key";

/// How long "the library is hidden / visible" and "the account exists"
/// are remembered per account.
const PRIVACY_MEMO_TTL: Duration = Duration::from_secs(60);

/// Accounts remembered at once; when full, the memo starts over.
const PRIVACY_MEMO_CAPACITY: usize = 4_096;

/// A small per-account memo with a fixed lifetime, in process memory.
struct Memo<V>(Mutex<HashMap<SteamId, (V, Instant)>>);

impl<V: Copy> Memo<V> {
    fn new() -> Self {
        Memo(Mutex::new(HashMap::new()))
    }

    fn get(&self, user: SteamId) -> Option<V> {
        let entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .get(&user)
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(value, _)| *value)
    }

    fn put(&self, user: SteamId, value: V) {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= PRIVACY_MEMO_CAPACITY && !entries.contains_key(&user) {
            let now = Instant::now();
            entries.retain(|_, (_, until)| now < *until);
            if entries.len() >= PRIVACY_MEMO_CAPACITY {
                entries.clear();
            }
        }
        entries.insert(user, (value, Instant::now() + PRIVACY_MEMO_TTL));
    }
}

/// [`PlayerData`] backed by the Steam Web API.
///
/// Every method fails with [`Error::NotConfigured`] when no API key was
/// given: the per-account methods all require one.
pub struct SteamWebApi {
    api: Arc<Upstream>,
    key: Option<ApiKey>,
    /// Whether the account's game details were visible when last asked.
    library_visible: Memo<bool>,
    /// Whether the id belonged to an account when last asked.
    account_exists: Memo<bool>,
}

impl std::fmt::Debug for SteamWebApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The memos hold account ids, which are personal: not printed.
        f.debug_struct("SteamWebApi")
            .field("api", &self.api)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: DeserializeOwned"))]
struct Envelope<T> {
    #[serde(default = "Option::default", deserialize_with = "de::lenient")]
    response: Option<T>,
}

#[derive(Deserialize)]
struct Players {
    #[serde(default, deserialize_with = "de::lenient_vec")]
    players: Vec<WirePlayer>,
}

#[derive(Deserialize)]
struct WirePlayer {
    #[serde(default, deserialize_with = "de::opt_u64")]
    steamid: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    personaname: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    profileurl: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    avatarfull: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    avatarmedium: Option<String>,
    #[serde(default, deserialize_with = "de::opt_string")]
    avatar: Option<String>,
    #[serde(default, deserialize_with = "de::opt_u64")]
    communityvisibilitystate: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_i64")]
    timecreated: Option<i64>,
    #[serde(default, deserialize_with = "de::opt_string")]
    loccountrycode: Option<String>,
}

#[derive(Deserialize)]
struct GameList {
    /// `game_count` for owned games, `total_count` for recently played.
    #[serde(default, alias = "total_count", deserialize_with = "de::opt_u64")]
    game_count: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_vec")]
    games: Option<Vec<WireGame>>,
}

impl GameList {
    /// Steam sent at least one of the fields it sends for a visible library.
    fn is_visible(&self) -> bool {
        self.games.is_some() || self.game_count.is_some()
    }
}

#[derive(Deserialize)]
struct WireGame {
    #[serde(deserialize_with = "de::opt_u32")]
    appid: Option<u32>,
    #[serde(default, deserialize_with = "de::opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    playtime_forever: u64,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    playtime_2weeks: u64,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    playtime_deck_forever: u64,
    #[serde(default, deserialize_with = "de::opt_i64")]
    rtime_last_played: Option<i64>,
}

impl WireGame {
    fn into_model(self) -> Option<OwnedGame> {
        let app_id = AppId(self.appid?);
        Some(OwnedGame {
            app_id,
            // Unvetted apps can come without a name; a placeholder carrying
            // the id is more useful downstream than an empty string.
            name: self
                .name
                .map(|name| text::name(&name))
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| format!("App {app_id}")),
            playtime_minutes: minutes(self.playtime_forever),
            playtime_2weeks_minutes: minutes(self.playtime_2weeks),
            // Steam uses 0 for "never played or unknown".
            last_played: self.rtime_last_played.filter(|at| *at > 0),
            playtime_deck_minutes: minutes(self.playtime_deck_forever),
        })
    }
}

fn minutes(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[derive(Deserialize)]
struct Wishlist {
    #[serde(default, deserialize_with = "de::opt_vec")]
    items: Option<Vec<WireWish>>,
}

#[derive(Deserialize)]
struct WireWish {
    #[serde(deserialize_with = "de::opt_u32")]
    appid: Option<u32>,
    #[serde(default, deserialize_with = "de::u64_or_zero")]
    priority: u64,
    #[serde(default, deserialize_with = "de::opt_i64")]
    date_added: Option<i64>,
}

#[derive(Deserialize)]
struct StatsEnvelope {
    #[serde(default, deserialize_with = "de::lenient")]
    playerstats: Option<PlayerStats>,
}

#[derive(Deserialize)]
struct PlayerStats {
    #[serde(default, deserialize_with = "de::opt_string")]
    error: Option<String>,
    #[serde(default, deserialize_with = "de::lenient_vec")]
    achievements: Vec<WireAchievement>,
}

#[derive(Deserialize)]
struct WireAchievement {
    #[serde(default, deserialize_with = "de::bool_or_false")]
    achieved: bool,
    #[serde(default, deserialize_with = "de::opt_i64")]
    unlocktime: Option<i64>,
}

#[derive(Deserialize)]
struct Vanity {
    #[serde(default, deserialize_with = "de::opt_u64")]
    success: Option<u64>,
    #[serde(default, deserialize_with = "de::opt_u64")]
    steamid: Option<u64>,
}

impl SteamWebApi {
    /// `api` must point at the Web API host and should be shared with
    /// [`crate::SteamStore`], which uses the same host and so the same quota.
    pub fn new(api: Arc<Upstream>, key: Option<ApiKey>) -> Self {
        SteamWebApi {
            api,
            key,
            library_visible: Memo::new(),
            account_exists: Memo::new(),
        }
    }

    fn get(&self, path: &str) -> Result<Request> {
        let key = self.key.as_ref().ok_or_else(|| {
            Error::NotConfigured(
                "no Steam Web API key is configured, so Steam account data cannot be read"
                    .to_owned(),
            )
        })?;
        Ok(Request::get(path).key_header(KEY_HEADER, Some(key)))
    }

    /// Sends a request and unwraps the `{"response": {...}}` envelope.
    async fn call<T: DeserializeOwned>(&self, request: Request) -> Result<T> {
        let reply = self.api.send(&request).await?.success()?;
        unwrap_response(&reply)
    }

    async fn summary(&self, user: SteamId) -> Result<Option<PlayerSummary>> {
        let request = self
            .get("/ISteamUser/GetPlayerSummaries/v2/")?
            .query("steamids", user.to_string());
        let players: Players = self.call(request).await?;
        Ok(players
            .players
            .into_iter()
            .find(|player| player.steamid == Some(user.as_u64()))
            .map(|player| PlayerSummary {
                steam_id: user,
                persona_name: text::name(&player.personaname.unwrap_or_default()),
                // Built here rather than taken from the answer: it is
                // shown as a link, and the id is all it depends on.
                profile_url: text::https_url(player.profileurl)
                    .filter(|url| url.starts_with("https://steamcommunity.com/"))
                    .unwrap_or_else(|| format!("https://steamcommunity.com/profiles/{user}/")),
                avatar_url: text::https_url(player.avatarfull)
                    .or_else(|| text::https_url(player.avatarmedium))
                    .or_else(|| text::https_url(player.avatar)),
                visibility: match player.communityvisibilitystate {
                    Some(3) => ProfileVisibility::Public,
                    Some(2) => ProfileVisibility::FriendsOnly,
                    Some(1) => ProfileVisibility::Private,
                    _ => ProfileVisibility::Unknown,
                },
                created_at: player.timecreated.filter(|at| *at > 0),
                country: text::country_code(player.loccountrycode),
            }))
    }

    async fn owned(&self, user: SteamId, with_names: bool) -> Result<GameList> {
        let mut request = self
            .get("/IPlayerService/GetOwnedGames/v1/")?
            .query("steamid", user.to_string())
            // Free games are left out by default; the ones the user actually
            // played belong to their taste profile.
            .query("include_played_free_games", "1")
            // Steam hides apps it has not vetted unless asked, which makes
            // the list shorter than the user's own library view.
            .query("skip_unvetted_apps", "false");
        if with_names {
            request = request.query("include_appinfo", "1");
        }
        self.call(request).await
    }

    /// Whether this key may see the account's game details at all; see the
    /// module documentation for why the library is the probe.
    async fn game_details_visible(&self, user: SteamId) -> Result<bool> {
        if let Some(visible) = self.library_visible.get(user) {
            return Ok(visible);
        }
        let visible = self.owned(user, false).await?.is_visible();
        self.library_visible.put(user, visible);
        Ok(visible)
    }

    /// Why a hidden library is hidden: the account's choice, or there is
    /// no such account. A failed summary lookup must not mask the answer
    /// we already have, so it reads as "private".
    async fn hidden_library_error(&self, user: SteamId) -> Error {
        let exists = match self.account_exists.get(user) {
            Some(exists) => exists,
            None => match self.summary(user).await {
                Ok(found) => {
                    let exists = found.is_some();
                    self.account_exists.put(user, exists);
                    exists
                }
                Err(_) => true,
            },
        };
        if exists {
            Error::PrivateProfile
        } else {
            Error::NotFound(format!("Steam account {user}"))
        }
    }

    /// Resolves an empty answer for a list that shares the library's privacy
    /// setting: empty because hidden, or genuinely empty?
    async fn empty_or_private<T>(&self, user: SteamId) -> Result<Vec<T>> {
        if self.game_details_visible(user).await? {
            Ok(Vec::new())
        } else {
            Err(Error::PrivateProfile)
        }
    }
}

fn unwrap_response<T: DeserializeOwned>(reply: &Reply) -> Result<T> {
    reply
        .json::<Envelope<T>>()?
        .response
        .ok_or_else(|| reply.unexpected("the answer has no usable `response` object"))
}

#[async_trait]
impl PlayerData for SteamWebApi {
    async fn player_summary(&self, user: SteamId) -> Result<PlayerSummary> {
        self.summary(user)
            .await?
            .ok_or_else(|| Error::NotFound(format!("Steam account {user}")))
    }

    async fn owned_games(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        let list = self.owned(user, true).await?;
        self.library_visible.put(user, list.is_visible());
        if !list.is_visible() {
            // Hidden, unless the id does not belong to any account.
            return Err(self.hidden_library_error(user).await);
        }
        Ok(list
            .games
            .unwrap_or_default()
            .into_iter()
            .filter_map(WireGame::into_model)
            .collect())
    }

    async fn recently_played(&self, user: SteamId) -> Result<Vec<OwnedGame>> {
        let request = self
            .get("/IPlayerService/GetRecentlyPlayedGames/v1/")?
            .query("steamid", user.to_string())
            // 0 asks for every game played in the window, not a top N.
            .query("count", "0");
        let list: GameList = self.call(request).await?;
        if !list.is_visible() {
            return self.empty_or_private(user).await;
        }
        let mut games: Vec<OwnedGame> = list
            .games
            .unwrap_or_default()
            .into_iter()
            .filter_map(WireGame::into_model)
            .collect();
        games.sort_by_key(|game| std::cmp::Reverse(game.playtime_2weeks_minutes));
        Ok(games)
    }

    async fn wishlist(&self, user: SteamId) -> Result<Vec<WishlistItem>> {
        let request = self
            .get("/IWishlistService/GetWishlist/v1/")?
            .query("steamid", user.to_string());
        let wishlist: Wishlist = self.call(request).await?;
        let Some(items) = wishlist.items else {
            return self.empty_or_private(user).await;
        };
        Ok(items
            .into_iter()
            .filter_map(|item| {
                Some(WishlistItem {
                    app_id: AppId(item.appid?),
                    priority: u32::try_from(item.priority).unwrap_or(u32::MAX),
                    added_at: item.date_added.filter(|at| *at > 0),
                })
            })
            .collect())
    }

    async fn achievements(&self, user: SteamId, app: AppId) -> Result<Option<AchievementProgress>> {
        let request = self
            .get("/ISteamUserStats/GetPlayerAchievements/v1/")?
            .query("steamid", user.to_string())
            .query("appid", app.to_string());
        let reply = self.api.send(&request).await?;

        // This method reports "private" and "no achievements" as 403 and 400
        // with an explanation in the body, so the body is read before the
        // status is allowed to mean "bad key".
        let stats = reply
            .json::<StatsEnvelope>()
            .ok()
            .and_then(|envelope| envelope.playerstats);
        if let Some(reason) = stats.as_ref().and_then(|stats| stats.error.as_deref()) {
            let reason = reason.to_ascii_lowercase();
            if reason.contains("not public") {
                return Err(Error::PrivateProfile);
            }
            if reason.contains("no stats") {
                return Ok(None);
            }
        }
        let reply = reply.success()?;
        let stats =
            stats.ok_or_else(|| reply.unexpected("the answer has no `playerstats` object"))?;
        if stats.achievements.is_empty() {
            return Ok(None);
        }

        let unlocked: Vec<&WireAchievement> = stats
            .achievements
            .iter()
            .filter(|achievement| achievement.achieved)
            .collect();
        Ok(Some(AchievementProgress {
            app_id: app,
            unlocked: u32::try_from(unlocked.len()).unwrap_or(u32::MAX),
            total: u32::try_from(stats.achievements.len()).unwrap_or(u32::MAX),
            last_unlocked_at: unlocked
                .iter()
                .filter_map(|achievement| achievement.unlocktime)
                .filter(|at| *at > 0)
                .max(),
        }))
    }

    /// `Ok(None)` means Steam answered that no profile has this name. Every
    /// error means the question was not answered (see the module
    /// documentation for which is which); in particular an unreachable
    /// Steam is [`Error::Upstream`] with `status: None`, never `Ok(None)`.
    async fn resolve_vanity(&self, name: &str) -> Result<Option<SteamId>> {
        let name = name.trim();
        // Steam wants only the last path segment of a profile URL. Catching
        // a pasted URL here gives a clearer error than Steam's "no match".
        if name.is_empty() || name.len() > 64 || name.contains(['/', '?', '#', ' ']) {
            return Err(Error::InvalidInput(
                "pass only the custom name from steamcommunity.com/id/<name>".to_owned(),
            ));
        }
        let request = self
            .get("/ISteamUser/ResolveVanityURL/v1/")?
            .query("vanityurl", name)
            // 1 = individual profile (as opposed to a group).
            .query("url_type", "1");
        let reply = self.api.send(&request).await?.success()?;
        let vanity: Vanity = unwrap_response(&reply)?;
        match (vanity.success, vanity.steamid.and_then(SteamId::new)) {
            (Some(1), Some(id)) => Ok(Some(id)),
            // 42 is Steam's "no match" result code.
            (Some(42), _) => Ok(None),
            _ => Err(reply.unexpected("the vanity lookup returned neither a match nor a miss")),
        }
    }
}
