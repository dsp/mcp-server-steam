//! [`SteamAdvisor`]: the [`Advisor`] implementation that composes the
//! ports with the pure logic.
//!
//! Each use case follows the same shape: fetch what it needs concurrently,
//! hand plain data to a pure function, return its output. The rules for
//! failures are:
//!
//! - **Personal data that Steam hides** (a private library or wishlist)
//!   never fails a use case that can still say something useful. The
//!   answer degrades and says so in `caveats` or `missing`.
//! - **A server without a Steam Web API key** has no account data at
//!   all. That is a way to run it, not an outage: what the store can
//!   answer is answered (search, game facts, buy advice, store deals and
//!   store recommendations) with one sentence that names the setting,
//!   and only a request that needs the account alone (the library, the
//!   wishlist, the backlog) fails, with the error that names the key.
//! - **Optional upstreams** (the price tracker, parts of the store
//!   metadata) degrade the same way.
//! - **What the use case is about** does fail it: `library` needs the
//!   library, `game` needs the game.
//! - **Store pages** come back from the catalog in one of four states,
//!   and each is passed on as what it is: a page; a page that is an older
//!   copy because the store could not be reached (its age is stated and
//!   its price is never presented as current); no page on the store
//!   (removed, or a wrong id); and not loaded right now (unknown, never
//!   "not found": the answer is marked partial, counts what is missing
//!   and suggests asking again).
//! - **Cancellation** always propagates.
//! - **Storage** failures always propagate: memories are the user's own
//!   words, and silently ignoring them would make advice contradict what
//!   the user asked for.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::future::join_all;
use futures_util::stream::{self, StreamExt};

use crate::advice::{AdviceInput, LibraryAccess, PriceHistoryStatus, advise};
use crate::advisor::{Advisor, AnalysisDepth, NoProgress, ProgressSink};
use crate::deals::{DealInput, WishlistInput, deals, history_candidates, wishlist_view};
use crate::ids::{AppId, SteamId};
use crate::library::{self, by_name_then_id};
use crate::memory::{
    GameVerdict, Memory, MemoryFilter, MemoryId, MemoryPatch, NewMemory, RecommendationLogEntry,
    RecommendationOutcome, Rule, SavedMemory, sanitize_name, validate_rule, validate_text,
};
use crate::model::{
    AppKind, Availability, FeaturedLists, OwnedGame, Platforms, PriceHistory, Region, SearchHit,
    StoreApp, UnixSeconds, WishlistItem,
};
use crate::output::{
    AdviceSet, BacklogCoverage, DealRequest, DealSet, GameCard, GameReport, LibraryPage,
    LibraryQuery, Ownership, ProfileOverview, RecentActivity, RecommendRequest, RecommendationSet,
    Sampled, StoreGaps, TasteProfile, Unanswered, UnansweredReason, WishlistView,
};
use crate::ports::{
    AppAnswer, Catalog, CatalogAnswer, CatalogApp, Clock, MemoryStore, PlayerData,
    PriceHistoryProvider, StalePages,
};
use crate::recommend::{
    BacklogPlanInput, DISMISSED_WINDOW_SECONDS, PlanInput, RecommendInput, backlog_caveat,
    backlog_ids, plan_backlog, plan_candidates, prerank_backlog, recommend, review_share,
    wants_backlog, wants_store, wants_wishlist,
};
use crate::taste::{NO_TASTE, TasteModel};
use crate::text::{self, percent};
use crate::{Error, Result};

/// Most games one `buy_advice` call may ask about. Each costs a price
/// history lookup, and an answer about more games stops being advice.
pub const MAX_ADVICE_APPS: usize = 5;

/// Most search results returned, whatever the caller asks for.
pub const MAX_SEARCH_RESULTS: usize = 25;

/// Longest accepted search term, in characters.
pub const MAX_SEARCH_TERM_CHARS: usize = 100;

/// How many of the most played games the profile overview lists.
const PROFILE_TOP_GAMES: usize = 5;

/// How many liked traits a taste profile lists.
const PROFILE_LIKES: usize = 15;

/// What every progress report during metadata loading says.
const LOADING_MESSAGE: &str = "Loading store data";

/// Tunables of [`SteamAdvisor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisorConfig {
    /// The store region. When [`AdvisorConfig::region_is_explicit`] is
    /// set it is used as it is; otherwise it is the fallback for players
    /// whose profile does not state a country.
    pub default_region: Region,
    /// True when the operator chose `default_region` deliberately (a
    /// `--country` flag or its environment variable). An explicit region
    /// wins over the country on the player's Steam profile, so that
    /// prices are in the currency the operator asked for. Leave it false
    /// when the region is merely a built-in default, and in hosted
    /// multi-user mode, where each player's profile country is the right
    /// choice.
    pub region_is_explicit: bool,
    /// How many of the most played games a quick analysis looks at. The
    /// top 150 hold nearly all the hours of a typical library, and the
    /// rest add lookups without changing the profile.
    pub quick_analysis_games: usize,
    /// Most recommendation, deal or wishlist candidates looked up per call.
    pub candidate_cap: usize,
    /// How many backlog games that were never looked up before are looked
    /// up per buy advice or game report, to find "similar games you
    /// already own". Backlog games the catalog already has a page for
    /// are used without a lookup.
    pub backlog_scan: usize,
    /// Apps requested from the catalog in one call.
    pub metadata_batch_size: usize,
    /// Catalog calls in flight at once.
    pub metadata_concurrency: usize,
    /// Price-history lookups per `deals` call; each is a tracker request.
    pub price_history_lookups: usize,
}

impl Default for AdvisorConfig {
    fn default() -> Self {
        AdvisorConfig {
            default_region: Region::default(),
            region_is_explicit: false,
            quick_analysis_games: 150,
            candidate_cap: 240,
            backlog_scan: 100,
            metadata_batch_size: 50,
            metadata_concurrency: 4,
            price_history_lookups: 12,
        }
    }
}

/// The application service behind every MCP tool.
pub struct SteamAdvisor {
    players: Arc<dyn PlayerData>,
    catalog: Arc<dyn Catalog>,
    price_history: Option<Arc<dyn PriceHistoryProvider>>,
    memories: Arc<dyn MemoryStore>,
    clock: Arc<dyn Clock>,
    config: AdvisorConfig,
}

/// What we could learn about the acting user.
struct Personal {
    region: Region,
    owned: Vec<OwnedGame>,
    library: LibraryAccess,
    wishlist: Vec<WishlistItem>,
    /// Why the library is empty although the user may have one, when the
    /// reason is a failure rather than privacy.
    library_failure: Option<Error>,
    /// Why the wishlist is empty although the user may have one.
    wishlist_failure: Option<Error>,
    /// Set on a server without a Steam Web API key, where nothing about
    /// the account can be read: the failure that says so. Each use case
    /// words its own caveat (see [`no_key_caveat`]), so `caveats` holds
    /// none for it.
    no_key: Option<Error>,
    memories: Vec<Memory>,
    /// One sentence per piece of personal data that is missing.
    caveats: Vec<String>,
}

impl Personal {
    fn owned_game(&self, app: AppId) -> Option<&OwnedGame> {
        self.owned.iter().find(|g| g.app_id == app)
    }

    fn wishes(&self, app: AppId) -> bool {
        self.wishlist.iter().any(|w| w.app_id == app)
    }

    /// A card with this user's ownership and wishlist state filled in.
    fn card(&self, page: &CatalogApp) -> GameCard {
        let app = &page.app;
        let mut card = GameCard::from_store(app);
        card.owned = self.owned_game(app.app_id).map(Ownership::from);
        card.on_wishlist = self.wishes(app.app_id);
        card.stale_as_of = page.stale.then_some(page.fetched_at);
        card
    }

    fn owned_ids(&self) -> BTreeSet<AppId> {
        self.owned.iter().map(|game| game.app_id).collect()
    }
}

/// Store metadata that was looked up, with every app that was asked for
/// in exactly one state: a page (possibly an older copy), no page on the
/// store, or not loaded.
#[derive(Default)]
struct Fetched {
    /// The pages, fresh and stale alike.
    apps: Vec<StoreApp>,
    /// Pages among `apps` that are older copies, served because the
    /// store could not be reached: when each was fetched.
    stale: StalePages,
    /// Apps the store has no page for.
    missing: BTreeSet<AppId>,
    /// Apps that could not be looked up right now. They may exist.
    unresolved: BTreeSet<AppId>,
    /// How many apps were asked for.
    asked: usize,
    /// The first failure; what could be answered is still used.
    failure: Option<Error>,
}

impl Fetched {
    fn absorb(&mut self, answer: CatalogAnswer) {
        for page in answer.found {
            if page.stale {
                self.stale.insert(page.app.app_id, page.fetched_at);
            }
            self.apps.push(page.app);
        }
        self.missing.extend(answer.missing);
        self.unresolved.extend(answer.unresolved);
        if let Some(error) = answer.failure {
            self.failure.get_or_insert(error);
        }
    }

    /// Adds pages from the cache for apps that have none yet. They are
    /// background knowledge (tags of games the user owns), so their age
    /// is not tracked.
    fn fill_from_cache(&mut self, pages: &[CatalogApp]) {
        let have: BTreeSet<AppId> = self.apps.iter().map(|app| app.app_id).collect();
        for page in pages {
            if !have.contains(&page.app.app_id) {
                self.apps.push(page.app.clone());
            }
        }
    }

    /// The older copies whose price a reader may take for current: those
    /// of games the user does not own. Pages of owned games only
    /// contribute tags, which do not go out of date in a week.
    fn stale_offers(&self, owned: &BTreeSet<AppId>) -> Vec<UnixSeconds> {
        self.stale
            .iter()
            .filter(|(id, _)| !owned.contains(id))
            .map(|(_, fetched_at)| *fetched_at)
            .collect()
    }

    /// True when the answer built on this is partial or rests on older
    /// data: pages could not be loaded, or prices come from older copies.
    fn degraded(&self, owned: &BTreeSet<AppId>) -> bool {
        !self.unresolved.is_empty() || !self.stale_offers(owned).is_empty()
    }

    /// The counts behind [`Fetched::caveats`].
    fn counts(&self, owned: &BTreeSet<AppId>) -> StoreGaps {
        let stale = self.stale_offers(owned);
        StoreGaps {
            looked_up: self.asked as u32,
            not_loaded: self.unresolved.len() as u32,
            stale: stale.len() as u32,
            oldest_stale_as_of: stale.iter().copied().min(),
        }
    }

    /// The counts, when there is anything to report.
    fn gaps(&self, owned: &BTreeSet<AppId>) -> Option<StoreGaps> {
        self.counts(owned).reportable()
    }

    /// One sentence about pages that could not be loaded, with counts,
    /// and one about prices from older copies, with their age.
    fn caveats(&self, owned: &BTreeSet<AppId>, now: UnixSeconds) -> Vec<String> {
        let mut caveats = Vec::new();
        if !self.unresolved.is_empty() {
            let reason = self
                .failure
                .as_ref()
                .map_or("the service did not answer properly", outage);
            caveats.push(format!(
                "Store pages could not be loaded right now for {} of the {} games this answer looked at ({reason}); those are unknown here and the answer is based on the rest. Try again later.",
                self.unresolved.len(),
                self.asked
            ));
        }
        let stale = self.stale_offers(owned);
        if let Some(oldest) = stale.iter().copied().min() {
            caveats.push(stale_caveat(stale.len(), now.saturating_sub(oldest)));
        }
        caveats
    }

    /// The failure, when it left nothing at all to work with.
    fn total_failure(&mut self) -> Option<Error> {
        if self.apps.is_empty() && !self.unresolved.is_empty() {
            Some(self.failure.take().unwrap_or_else(unreachable_store))
        } else {
            None
        }
    }

    /// The failure, when none of `candidates` loaded and at least one of them
    /// could not be fetched (even if played games for taste were cached).
    fn candidate_failure(&mut self, candidates: &[AppId]) -> Option<Error> {
        if candidates.is_empty() {
            return None;
        }
        let any_loaded = candidates
            .iter()
            .any(|id| self.apps.iter().any(|app| app.app_id == *id));
        let any_unresolved = candidates.iter().any(|id| self.unresolved.contains(id));
        if !any_loaded && any_unresolved {
            Some(self.failure.take().unwrap_or_else(unreachable_store))
        } else {
            None
        }
    }
}

/// "Steam could not be reached: 3 games are shown with store data from
/// up to 3 days ago; prices may have changed."
fn stale_caveat(pages: usize, oldest_age: i64) -> String {
    let age = text::age(oldest_age);
    if pages == 1 {
        format!(
            "Steam could not be reached: 1 game is shown with store data from {age} ago; prices may have changed."
        )
    } else {
        format!(
            "Steam could not be reached: {pages} games are shown with store data from up to {age} ago; prices may have changed."
        )
    }
}

/// The failure reported when a catalog names none.
fn unreachable_store() -> Error {
    Error::Upstream {
        service: "Steam store",
        status: None,
        message: "the store could not be reached".to_owned(),
    }
}

/// Why a source could not be loaded, in plain words. Caveats are read to
/// the user, so they never carry transport details (URLs, DNS or TLS
/// errors); those go to the log.
fn outage(error: &Error) -> &'static str {
    match error {
        Error::RateLimited { .. } => "the service is limiting requests right now",
        Error::Unauthorized(_) => "the configured credentials were rejected",
        Error::NotConfigured(_) => "it is not configured on this server",
        Error::Upstream { .. } => "the service did not answer properly",
        Error::Storage(_) => "local storage failed",
        Error::PrivateProfile => "it is private",
        Error::NotFound(_) | Error::InvalidInput(_) | Error::Cancelled => "the request failed",
    }
}

/// The store was asked and has no page for the app: the one case that is
/// "not found".
fn no_store_page(app: AppId) -> Error {
    Error::NotFound(format!(
        "app {app} has no store page (it was removed from the store, or the id is wrong)"
    ))
}

/// The store could not be asked about the app. That is never "not
/// found": the failure is passed on as what it is, naming the app, so
/// the caller is told to try again (or that a key was rejected).
fn not_loaded(app: AppId, failure: Error) -> Error {
    match failure {
        Error::Upstream {
            service,
            status,
            message,
        } => Error::Upstream {
            service,
            status,
            message: format!(
                "the store page of app {app} could not be loaded right now, so nothing can be said about it yet ({message})"
            ),
        },
        other => other,
    }
}

/// What to tell the user about a requested game without advice.
fn unanswered(app: AppId, failure: Option<&Error>) -> Unanswered {
    match failure {
        None => Unanswered {
            app_id: app,
            reason: UnansweredReason::NoStorePage,
            detail: format!(
                "App {app} has no store page: it was removed from the store, or the id is wrong."
            ),
        },
        Some(error) => Unanswered {
            app_id: app,
            reason: UnansweredReason::NotLoaded,
            detail: format!(
                "The store page of app {app} could not be loaded right now ({}). The game may well exist; try again later.",
                outage(error)
            ),
        },
    }
}

/// What the store says about selling a game here, when it is not simply
/// on sale.
fn availability_caveat(app: &StoreApp) -> Option<String> {
    match app.availability {
        Availability::Available => None,
        Availability::NotSoldInCountry => Some(
            "Not sold in your country: Steam lists this game but does not offer it in your store region."
                .to_owned(),
        ),
        Availability::Delisted => Some(
            "No longer sold on Steam: the store page is hidden or the game has been delisted."
                .to_owned(),
        ),
    }
}

/// What to say about a single page that is an older copy.
fn stale_page_caveat(page: &CatalogApp, now: UnixSeconds) -> Option<String> {
    if !page.stale {
        return None;
    }
    let age = text::age(now.saturating_sub(page.fetched_at));
    let priceless = page.app.price.is_none() && !page.app.is_free && !page.app.release.coming_soon;
    Some(if priceless && page.app.availability.is_available() {
        format!(
            "Steam could not be reached: this is store data from {age} ago, and the current price is unknown."
        )
    } else {
        format!(
            "Steam could not be reached: this is store data from {age} ago; prices may have changed."
        )
    })
}

/// How a quick analysis was limited, when it was: the `take` most played
/// of the played games.
fn sampled(owned: &[OwnedGame], take: usize) -> Option<Sampled> {
    let mut minutes: Vec<u64> = owned
        .iter()
        .filter(|game| game.is_played())
        .map(|game| u64::from(game.playtime_minutes))
        .collect();
    if minutes.len() <= take {
        return None;
    }
    minutes.sort_unstable_by(|a, b| b.cmp(a));
    let total: u64 = minutes.iter().sum();
    let analysed: u64 = minutes.iter().take(take).sum();
    let share = if total == 0 {
        0.0
    } else {
        analysed as f64 / total as f64
    };
    Some(Sampled {
        analysed: take as u32,
        total: minutes.len() as u32,
        playtime_share: (share * 1000.0).round() / 1000.0,
    })
}

/// Separates "the data is missing" from "stop": cancellation propagates,
/// any other failure becomes an empty value plus the reason.
fn tolerate<T: Default>(result: Result<T>) -> Result<(T, Option<Error>)> {
    match result {
        Ok(value) => Ok((value, None)),
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(error) => Ok((T::default(), Some(error))),
    }
}

fn library_caveat(error: &Error) -> (LibraryAccess, String) {
    match error {
        Error::PrivateProfile => (
            LibraryAccess::Private,
            "Your Steam library is private, so owned games and play history are unknown."
                .to_owned(),
        ),
        other => (
            LibraryAccess::Unavailable,
            format!(
                "Your Steam library could not be loaded ({}), so which games you own and what you play are unknown for this answer.",
                outage(other)
            ),
        ),
    }
}

/// What a store-based answer says on a server without a Steam Web API
/// key: one sentence that names the setting and ends with what its
/// absence means for the answer at hand.
fn no_key_caveat(consequence: &str) -> String {
    format!(
        "No Steam Web API key is set (STEAM_API_KEY), so your library is unknown: {consequence}."
    )
}

/// What an unknown library means for a list of store games.
const UNFILTERED: &str =
    "games you own are not filtered out and nothing is ranked by your play history";

/// What an unknown library means for a report on one game.
const UNJUDGED: &str = "whether you own this game and how it fits your taste cannot be said";

/// Says which of the sources a request asked for were left out because
/// they need the key.
fn keyless_sources_caveat(sources: &[&str]) -> Option<String> {
    let (names, verb) = match sources {
        [] => return None,
        [one] => (format!("The {one}"), "needs"),
        [first, second] => (format!("The {first} and the {second}"), "need"),
        many => (format!("The {}", many.join(", ")), "need"),
    };
    Some(format!(
        "{names} {verb} that key, so only store games are included."
    ))
}

/// Logs why a piece of personal data is missing. A private profile is
/// routine and a missing key is reported once when the server starts, so
/// only real failures are worth a warning on every call.
fn log_missing(what: &'static str, error: &Error) {
    match error {
        Error::PrivateProfile => {}
        Error::NotConfigured(_) => tracing::debug!(%error, what, "not loaded: no API key"),
        _ => tracing::warn!(%error, what, "personal data could not be loaded"),
    }
}

fn wishlist_caveat(error: &Error) -> String {
    match error {
        Error::PrivateProfile => {
            "Your Steam wishlist is private, so wishlist games are not included.".to_owned()
        }
        other => format!(
            "Your Steam wishlist could not be loaded ({}), so wishlist games are not included.",
            outage(other)
        ),
    }
}

/// Removes duplicates, keeping the first occurrence of each id.
fn unique(ids: impl IntoIterator<Item = AppId>) -> Vec<AppId> {
    let mut seen = BTreeSet::new();
    ids.into_iter().filter(|id| seen.insert(*id)).collect()
}

/// A valid ISO 3166-1 alpha-2 code in upper case, or `None`.
fn country_code(raw: &str) -> Option<String> {
    let code = raw.trim();
    let valid = code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic());
    valid.then(|| code.to_ascii_uppercase())
}

/// A card for a search hit whose store page could not be loaded.
fn card_from_hit(hit: &SearchHit) -> GameCard {
    GameCard {
        app_id: hit.app_id,
        name: hit.name.clone(),
        kind: AppKind::Game,
        store_url: format!("https://store.steampowered.com/app/{}", hit.app_id),
        header_image: None,
        short_description: None,
        is_free: false,
        price: hit.price.clone(),
        availability: Availability::Available,
        stale_as_of: None,
        review_percent: None,
        review_count: None,
        review_label: None,
        tags: Vec::new(),
        release_date: None,
        coming_soon: false,
        early_access: false,
        platforms: Platforms::default(),
        deck: None,
        owned: None,
        on_wishlist: false,
    }
}

impl SteamAdvisor {
    pub fn new(
        players: Arc<dyn PlayerData>,
        catalog: Arc<dyn Catalog>,
        price_history: Option<Arc<dyn PriceHistoryProvider>>,
        memories: Arc<dyn MemoryStore>,
        clock: Arc<dyn Clock>,
        config: AdvisorConfig,
    ) -> Self {
        SteamAdvisor {
            players,
            catalog,
            price_history,
            memories,
            clock,
            config,
        }
    }

    pub fn config(&self) -> &AdvisorConfig {
        &self.config
    }

    /// The store region for a user, and a caveat when it is a fallback.
    ///
    /// An explicitly configured region always wins. Otherwise it is the
    /// country on the player's profile when that is public, with the
    /// configured language, and the default when the profile states
    /// none or the server has no key to read it with. When the profile
    /// cannot be loaded the default is used and the caveat says so;
    /// cancellation is never swallowed.
    async fn region(&self, user: SteamId) -> Result<(Region, Option<String>)> {
        let fallback = self.config.default_region.clone();
        if self.config.region_is_explicit {
            return Ok((fallback, None));
        }
        let summary = match self.players.player_summary(user).await {
            Ok(summary) => summary,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            // Without a key there is no profile to read a country from:
            // the configured region is simply the region.
            Err(error @ Error::NotConfigured(_)) => {
                log_missing("the player summary", &error);
                return Ok((fallback, None));
            }
            Err(error) => {
                log_missing("the player summary", &error);
                let caveat = format!(
                    "Your Steam profile could not be loaded ({}), so prices are for the default store region {}.",
                    outage(&error),
                    fallback.country
                );
                return Ok((fallback, Some(caveat)));
            }
        };
        let country = summary.country.and_then(|raw| country_code(&raw));
        Ok(match country {
            Some(country) => (
                Region {
                    country,
                    language: fallback.language,
                },
                None,
            ),
            None => (fallback, None),
        })
    }

    async fn active_memories(&self, user: SteamId) -> Result<Vec<Memory>> {
        self.memories.list(user, &MemoryFilter::default()).await
    }

    /// Loads region, library, wishlist and memories concurrently,
    /// degrading what Steam hides.
    async fn personal(&self, user: SteamId) -> Result<Personal> {
        let (region, owned, wishlist, memories) = futures_util::join!(
            self.region(user),
            self.players.owned_games(user),
            self.players.wishlist(user),
            self.active_memories(user),
        );
        let (region, region_caveat) = region?;
        let (owned, library_failure) = tolerate(owned)?;
        let (wishlist, wishlist_failure) = tolerate(wishlist)?;
        let mut caveats = Vec::new();
        // A private library and a server without a Web API key are
        // standing conditions, not outages: the store-based answers are
        // still worth giving.
        let (library, library_failure, no_key) = match library_failure {
            None => (LibraryAccess::Available, None, None),
            Some(error) => {
                log_missing("the Steam library", &error);
                match error {
                    Error::NotConfigured(_) => (LibraryAccess::NoKey, None, Some(error)),
                    error => {
                        let (access, caveat) = library_caveat(&error);
                        caveats.push(caveat);
                        let outage = (access == LibraryAccess::Unavailable).then_some(error);
                        (access, outage, None)
                    }
                }
            }
        };
        if let Some(error) = &wishlist_failure {
            log_missing("the Steam wishlist", error);
            // The sentence about the missing key covers the wishlist too.
            if no_key.is_none() || !matches!(error, Error::NotConfigured(_)) {
                caveats.push(wishlist_caveat(error));
            }
        }
        caveats.extend(region_caveat);
        Ok(Personal {
            region,
            owned,
            library,
            wishlist,
            library_failure,
            wishlist_failure,
            no_key,
            memories: memories?,
            caveats,
        })
    }

    /// Looks up store metadata in batches, a few at a time, reporting
    /// progress after each batch. Apps of a failed batch are recorded as
    /// not loaded; the other batches are still used.
    async fn fetch_apps(
        &self,
        ids: Vec<AppId>,
        region: &Region,
        progress: &dyn ProgressSink,
    ) -> Result<Fetched> {
        let ids = unique(ids);
        let total = ids.len() as u64;
        let mut fetched = Fetched {
            asked: ids.len(),
            ..Fetched::default()
        };
        if total == 0 {
            return Ok(fetched);
        }
        progress.report(0, total, LOADING_MESSAGE);
        // The batch futures are created up front and only polled by
        // `buffered`, a few at a time and in order.
        let lookups: Vec<_> = ids
            .chunks(self.config.metadata_batch_size.max(1))
            .map(|batch| self.fetch_batch(batch.to_vec(), region))
            .collect();
        let mut batches = stream::iter(lookups).buffered(self.config.metadata_concurrency.max(1));
        let mut done = 0;
        while let Some((batch, result)) = batches.next().await {
            done += batch.len() as u64;
            match result {
                Ok(answer) => fetched.absorb(answer),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    tracing::warn!(%error, "a store metadata batch failed");
                    fetched.absorb(CatalogAnswer::unresolved(&batch, error));
                }
            }
            progress.report(done, total, LOADING_MESSAGE);
        }
        if let Some(error) = &fetched.failure {
            tracing::warn!(
                %error,
                not_loaded = fetched.unresolved.len(),
                stale = fetched.stale.len(),
                "store pages could not all be loaded"
            );
        }
        Ok(fetched)
    }

    /// One catalog call, with the apps it asked for.
    async fn fetch_batch(
        &self,
        batch: Vec<AppId>,
        region: &Region,
    ) -> (Vec<AppId>, Result<CatalogAnswer>) {
        let result = self.catalog.apps(&batch, region).await;
        (batch, result)
    }

    /// What the catalog already knows about these apps, without asking
    /// the store. A catalog that cannot say is the same as one that
    /// knows nothing.
    async fn known(&self, ids: &[AppId], region: &Region) -> Result<CatalogAnswer> {
        match self.catalog.cached_apps(ids, region).await {
            Ok(answer) => Ok(answer),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            Err(error) => {
                tracing::warn!(%error, "the store cache could not be read");
                Ok(CatalogAnswer {
                    unresolved: ids.to_vec(),
                    ..CatalogAnswer::default()
                })
            }
        }
    }

    /// The store pages a game is judged against: the user's most played
    /// games, and their backlog as far as it is known.
    ///
    /// The backlog costs no lookups for games the catalog already has a
    /// page for, however old; up to [`AdvisorConfig::backlog_scan`]
    /// games that were never looked up are looked up as well, so that
    /// the picture fills in over a few calls.
    async fn taste_context(&self, personal: &Personal) -> Result<Fetched> {
        let (mut ids, _) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        let backlog = backlog_ids(&personal.owned);
        let known = self.known(&backlog, &personal.region).await?;
        let plan = plan_backlog(&BacklogPlanInput {
            pool: &backlog,
            owned: &personal.owned,
            cached: &known.found,
            missing: &known.missing,
            ranked: &[],
            budget: self.config.backlog_scan,
            now: self.clock.now(),
        });
        ids.extend(plan.ids);
        let mut fetched = self.fetch_apps(ids, &personal.region, &NoProgress).await?;
        fetched.fill_from_cache(&known.found);
        Ok(fetched)
    }

    /// The apps a taste analysis needs: the most played games (all of
    /// them for a full analysis) and every game the user gave feedback
    /// on. The flag says whether all played games are included.
    fn evidence_ids(
        &self,
        owned: &[OwnedGame],
        memories: &[Memory],
        depth: AnalysisDepth,
    ) -> (Vec<AppId>, bool) {
        let mut played: Vec<&OwnedGame> = owned
            .iter()
            .filter(|g| crate::taste::playtime_evidence(g.playtime_minutes) > 0.0)
            .collect();
        played.sort_by(|a, b| {
            b.playtime_minutes
                .cmp(&a.playtime_minutes)
                .then_with(|| by_name_then_id(a, b))
        });
        let take = match depth {
            AnalysisDepth::Quick => self.config.quick_analysis_games,
            AnalysisDepth::Full => usize::MAX,
        };
        let rated = memories.iter().filter_map(|memory| match &memory.rule {
            Some(Rule::GameFeedback {
                app_id, verdict, ..
            }) if *verdict != GameVerdict::NotInterested => Some(*app_id),
            _ => None,
        });
        let ids = played.iter().take(take).map(|g| g.app_id).chain(rated);
        (ids.collect(), played.len() <= take)
    }

    /// Price history for one app, with the reason when there is none.
    async fn history_status(&self, app: AppId, region: &Region) -> Result<HistoryLookup> {
        let Some(provider) = &self.price_history else {
            return Ok(HistoryLookup::NotConfigured);
        };
        match provider.price_history(app, region).await {
            Ok(Some(history)) => Ok(HistoryLookup::Found(Box::new(history))),
            Ok(None) => Ok(HistoryLookup::Unknown),
            Err(Error::Cancelled) => Err(Error::Cancelled),
            Err(Error::NotConfigured(_)) => Ok(HistoryLookup::NotConfigured),
            Err(error) => {
                tracing::warn!(%error, %app, "price history lookup failed");
                Ok(HistoryLookup::Unavailable)
            }
        }
    }

    /// Validates a rule and, for game feedback, replaces the supplied
    /// name by the store's.
    async fn checked_rule(&self, user: SteamId, rule: Rule) -> Result<Rule> {
        let rule = validate_rule(rule)?;
        let Rule::GameFeedback {
            app_id, verdict, ..
        } = rule
        else {
            return Ok(rule);
        };
        let (region, _) = self.region(user).await?;
        let page = match self.catalog.app(app_id, &region).await? {
            AppAnswer::Found(page) => page,
            AppAnswer::Missing => return Err(no_store_page(app_id)),
            AppAnswer::Unresolved(error) => return Err(not_loaded(app_id, error)),
        };
        Ok(Rule::GameFeedback {
            app_id,
            name: sanitize_name(&page.app.name),
            verdict,
        })
    }

    fn check_expiry(&self, expires_at: Option<UnixSeconds>) -> Result<()> {
        match expires_at {
            Some(at) if at <= self.clock.now() => Err(Error::InvalidInput(
                "the expiry must be in the future; leave it out for a memory that does not expire"
                    .into(),
            )),
            _ => Ok(()),
        }
    }
}

/// The app a rule turns down: feedback of "not interested" or "disliked".
fn dismissed_app(rule: Option<&Rule>) -> Option<AppId> {
    match rule {
        Some(Rule::GameFeedback {
            app_id,
            verdict: GameVerdict::NotInterested | GameVerdict::Disliked,
            ..
        }) => Some(*app_id),
        _ => None,
    }
}

/// The outcome of asking the price tracker about one app.
enum HistoryLookup {
    Found(Box<PriceHistory>),
    Unknown,
    NotConfigured,
    Unavailable,
}

impl HistoryLookup {
    fn status(&self) -> PriceHistoryStatus<'_> {
        match self {
            HistoryLookup::Found(history) => PriceHistoryStatus::Available(history),
            HistoryLookup::Unknown => PriceHistoryStatus::Unknown,
            HistoryLookup::NotConfigured => PriceHistoryStatus::NotConfigured,
            HistoryLookup::Unavailable => PriceHistoryStatus::Unavailable,
        }
    }

    fn caveat(&self) -> Option<String> {
        let reason = match self {
            HistoryLookup::Found(_) => return None,
            HistoryLookup::Unknown => "the price tracker has no record of this game",
            HistoryLookup::NotConfigured => "no price tracker is configured",
            HistoryLookup::Unavailable => "the price tracker could not be reached",
        };
        Some(format!("Price history is unavailable: {reason}."))
    }
}

#[async_trait]
impl Advisor for SteamAdvisor {
    async fn profile(&self, user: SteamId) -> Result<ProfileOverview> {
        let (player, owned, memories) = futures_util::join!(
            self.players.player_summary(user),
            self.players.owned_games(user),
            self.active_memories(user),
        );
        let owned = match owned {
            Ok(owned) => Some(owned),
            Err(Error::PrivateProfile) => None,
            Err(error) => return Err(error),
        };
        Ok(ProfileOverview {
            player: player?,
            library: owned.as_deref().map(library::stats),
            library_private: owned.is_none(),
            top_games: owned
                .as_deref()
                .map(|games| library::top_games(games, PROFILE_TOP_GAMES))
                .unwrap_or_default(),
            memory_count: memories?.len() as u32,
        })
    }

    async fn library(&self, user: SteamId, query: &LibraryQuery) -> Result<LibraryPage> {
        let owned = self.players.owned_games(user).await?;
        Ok(library::page(&owned, query))
    }

    async fn recent_activity(&self, user: SteamId) -> Result<RecentActivity> {
        let (owned, recent) = futures_util::join!(
            self.players.owned_games(user),
            self.players.recently_played(user),
        );
        let mut games = owned?;
        // Steam's recently-played list also holds games that are not in
        // the owned list (free weekends, family sharing).
        let (recent, _) = tolerate(recent)?;
        let known: BTreeSet<AppId> = games.iter().map(|g| g.app_id).collect();
        games.extend(recent.into_iter().filter(|g| !known.contains(&g.app_id)));
        Ok(library::recent_activity(&games, self.clock.now()))
    }

    async fn taste_profile(
        &self,
        user: SteamId,
        depth: AnalysisDepth,
        progress: &dyn ProgressSink,
    ) -> Result<TasteProfile> {
        let (region, owned, memories) = futures_util::join!(
            self.region(user),
            self.players.owned_games(user),
            self.active_memories(user),
        );
        let ((region, _), owned, memories) = (region?, owned?, memories?);
        let (ids, covers_all) = self.evidence_ids(&owned, &memories, depth);
        let mut fetched = self.fetch_apps(ids, &region, progress).await?;
        if let Some(error) = fetched.total_failure() {
            return Err(error);
        }
        let now = self.clock.now();
        let owned_ids: BTreeSet<AppId> = owned.iter().map(|game| game.app_id).collect();
        let model = TasteModel::build(&owned, &fetched.apps, &memories, now);
        // Complete means: everything this depth set out to look at was
        // looked at. A quick analysis is limited on purpose, which
        // `sampled` says; that is not incompleteness.
        let complete = fetched.unresolved.is_empty();
        let mut profile = model.profile(library::stats(&owned), complete, PROFILE_LIKES);
        if !covers_all {
            profile.coverage.sampled = sampled(&owned, self.config.quick_analysis_games);
        }
        profile.degraded = !complete;
        profile.store_gaps = fetched.gaps(&owned_ids);
        profile.caveats = fetched.caveats(&owned_ids, now);
        Ok(profile)
    }

    async fn search_games(&self, user: SteamId, term: &str, limit: usize) -> Result<Vec<GameCard>> {
        let term = term.trim();
        if term.is_empty() {
            return Err(Error::InvalidInput("the search term is empty".into()));
        }
        if term.chars().count() > MAX_SEARCH_TERM_CHARS {
            return Err(Error::InvalidInput(format!(
                "the search term is longer than {MAX_SEARCH_TERM_CHARS} characters"
            )));
        }
        let limit = limit.clamp(1, MAX_SEARCH_RESULTS);
        let (region, _) = self.region(user).await?;
        let (hits, owned, wishlist) = futures_util::join!(
            self.catalog.search(term, &region, limit),
            self.players.owned_games(user),
            self.players.wishlist(user),
        );
        let hits = hits?;
        // Ownership and wishlist state are a courtesy on search results;
        // a private profile simply leaves them out.
        let (owned, _) = tolerate(owned)?;
        let (wishlist, _) = tolerate(wishlist)?;
        let ids: Vec<AppId> = hits.iter().map(|hit| hit.app_id).collect();
        // Results are still useful as bare names and prices when the
        // store pages cannot be loaded.
        let (pages, _) = tolerate(self.catalog.apps(&ids, &region).await)?;
        Ok(hits
            .iter()
            .take(limit)
            .map(|hit| {
                let page = pages.found.iter().find(|p| p.app.app_id == hit.app_id);
                let mut card = match page {
                    Some(page) => {
                        let mut card = GameCard::from_store(&page.app);
                        card.stale_as_of = page.stale.then_some(page.fetched_at);
                        card
                    }
                    None => card_from_hit(hit),
                };
                let copy = owned.iter().find(|game| game.app_id == hit.app_id);
                card.owned = copy.map(Ownership::from);
                card.on_wishlist = wishlist.iter().any(|wish| wish.app_id == hit.app_id);
                card
            })
            .collect())
    }

    async fn game(&self, user: SteamId, app: AppId) -> Result<GameReport> {
        let personal = self.personal(user).await?;
        let page = match self.catalog.app(app, &personal.region).await? {
            AppAnswer::Found(page) => *page,
            AppAnswer::Missing => return Err(no_store_page(app)),
            AppAnswer::Unresolved(error) => return Err(not_loaded(app, error)),
        };
        let owns = personal.owned_game(app).is_some();
        let (history, achievements, fetched) = futures_util::join!(
            self.history_status(app, &personal.region),
            async {
                if owns {
                    self.players.achievements(user, app).await
                } else {
                    Ok(None)
                }
            },
            self.taste_context(&personal),
        );
        let (history, fetched) = (history?, fetched?);
        let (achievements, _) = tolerate(achievements)?;
        let now = self.clock.now();
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);
        let owned_ids = personal.owned_ids();

        // What limits the report most comes first: whether the game can
        // be bought here at all, then how old the data is.
        let mut caveats: Vec<String> = Vec::new();
        caveats.extend(availability_caveat(&page.app));
        caveats.extend(stale_page_caveat(&page, now));
        if personal.no_key.is_some() {
            caveats.push(no_key_caveat(UNJUDGED));
        }
        caveats.extend(personal.caveats.iter().cloned());
        caveats.extend(fetched.caveats(&owned_ids, now));
        caveats.extend(history.caveat());
        if personal.library == LibraryAccess::Available && !taste.is_usable() {
            caveats
                .push("Too few played games to judge how well this game fits your taste.".into());
        }
        let feedback = personal.memories.iter().find(|memory| {
            matches!(&memory.rule, Some(Rule::GameFeedback { app_id, .. }) if *app_id == app)
        });
        let mut gaps = fetched.counts(&owned_ids);
        gaps.looked_up += 1;
        if page.stale {
            gaps.add_stale(page.fetched_at);
        }
        let game = personal.card(&page);
        let store = page.app;
        Ok(GameReport {
            game,
            recent_review_percent: review_share(store.recent_reviews.as_ref())
                .map(|(ratio, _)| percent(ratio)),
            achievements,
            feedback: feedback.cloned(),
            price_history: match history {
                HistoryLookup::Found(history) => Some(*history),
                _ => None,
            },
            taste: taste.is_usable().then(|| taste.taste_match(&store)),
            library_unknown: personal.library != LibraryAccess::Available,
            store_gaps: gaps.reportable(),
            caveats,
            metacritic: store.metacritic,
            genres: store.genres,
            features: store.features,
            developers: store.developers,
            publishers: store.publishers,
        })
    }

    async fn buy_advice(&self, user: SteamId, apps: &[AppId]) -> Result<AdviceSet> {
        if apps.is_empty() {
            return Err(Error::InvalidInput("no app ids were given".into()));
        }
        if apps.len() > MAX_ADVICE_APPS {
            return Err(Error::InvalidInput(format!(
                "at most {MAX_ADVICE_APPS} games can be advised on at once"
            )));
        }
        let personal = self.personal(user).await?;
        let region = &personal.region;
        let asked = unique(apps.iter().copied());
        let mut pages = match self.catalog.apps(&asked, region).await {
            Ok(answer) => answer,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error @ Error::InvalidInput(_)) => return Err(error),
            Err(error) => CatalogAnswer::unresolved(&asked, error),
        };
        // Nothing at all to advise on: say why, as an error. An outage
        // is reported as an outage, never as "no such game".
        if pages.found.is_empty() {
            return Err(match pages.unresolved.first() {
                Some(app) => {
                    not_loaded(*app, pages.failure.take().unwrap_or_else(unreachable_store))
                }
                None => no_store_page(asked[0]),
            });
        }
        let find = |id: &AppId| pages.found.iter().find(|page| page.app.app_id == *id);

        let (fetched, histories) = futures_util::join!(
            self.taste_context(&personal),
            join_all(asked.iter().map(|id| async move {
                match find(id) {
                    Some(_) => self
                        .history_status(*id, region)
                        .await
                        .map(|status| Some((*id, status))),
                    None => Ok(None),
                }
            })),
        );
        let fetched = fetched?;
        let mut history_by_id = BTreeMap::new();
        for entry in histories {
            if let Some((id, status)) = entry? {
                history_by_id.insert(id, status);
            }
        }
        let now = self.clock.now();
        let owned_ids = personal.owned_ids();
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);
        let context_caveats = fetched.caveats(&owned_ids, now);

        let mut set = AdviceSet {
            advice: Vec::with_capacity(apps.len()),
            unanswered: Vec::new(),
            degraded: false,
            store_gaps: None,
            caveats: Vec::new(),
        };
        let mut gaps = fetched.counts(&owned_ids);
        gaps.looked_up += asked.len() as u32;
        let mut stale_targets: BTreeMap<AppId, UnixSeconds> = BTreeMap::new();
        for id in apps {
            let (Some(page), Some(history)) = (find(id), history_by_id.get(id)) else {
                if set.unanswered.iter().all(|gap| gap.app_id != *id) {
                    let failure = pages.unresolved.contains(id).then(|| {
                        pages
                            .failure
                            .as_ref()
                            .map_or_else(unreachable_store, |error| {
                                // Only the kind of failure matters for the words.
                                match error {
                                    Error::RateLimited { service, .. } => Error::RateLimited {
                                        service,
                                        retry_after: None,
                                    },
                                    Error::Unauthorized(what) => Error::Unauthorized(what.clone()),
                                    Error::NotConfigured(what) => {
                                        Error::NotConfigured(what.clone())
                                    }
                                    _ => unreachable_store(),
                                }
                            })
                    });
                    set.unanswered.push(unanswered(*id, failure.as_ref()));
                }
                continue;
            };
            let store = &page.app;
            let owns_base_game = store
                .parent_app
                .filter(|_| personal.library == LibraryAccess::Available)
                .map(|parent| personal.owned_game(parent).is_some());
            let stale_as_of = page.stale.then_some(page.fetched_at);
            if let Some(as_of) = stale_as_of {
                stale_targets.insert(*id, as_of);
            }
            let mut item = advise(&AdviceInput {
                app: store,
                owned: personal.owned_game(*id),
                on_wishlist: personal.wishes(*id),
                owns_base_game,
                taste: &taste,
                library: personal.library,
                memories: &personal.memories,
                price_history: history.status(),
                stale_as_of,
                now,
            });
            item.game.stale_as_of = stale_as_of;
            item.missing.extend(context_caveats.iter().cloned());
            set.advice.push(item);
        }

        let not_loaded = set
            .unanswered
            .iter()
            .filter(|gap| gap.reason == UnansweredReason::NotLoaded)
            .count();
        let no_page = set.unanswered.len() - not_loaded;
        if not_loaded > 0 {
            set.caveats.push(format!(
                "{not_loaded} of the {} requested games could not be loaded from the store right now and got no advice; that does not mean they do not exist. Try again later.",
                asked.len()
            ));
        }
        if no_page > 0 {
            let games = if no_page == 1 {
                "game has"
            } else {
                "games have"
            };
            set.caveats.push(format!(
                "{no_page} requested {games} no store page (removed from the store, or a wrong id) and got no advice."
            ));
        }
        if let Some(oldest) = stale_targets.values().copied().min() {
            set.caveats.push(stale_caveat(
                stale_targets.len(),
                now.saturating_sub(oldest),
            ));
        }
        gaps.not_loaded += not_loaded as u32;
        for as_of in stale_targets.into_values() {
            gaps.add_stale(as_of);
        }
        set.caveats.extend(context_caveats);
        set.caveats.extend(personal.caveats);
        set.store_gaps = gaps.reportable();
        set.degraded = set.store_gaps.is_some();
        Ok(set)
    }

    async fn wishlist(&self, user: SteamId, limit: usize) -> Result<WishlistView> {
        let mut personal = self.personal(user).await?;
        match personal.wishlist_failure.take() {
            None => {}
            Some(Error::PrivateProfile) => {
                return Ok(WishlistView {
                    items: Vec::new(),
                    total: 0,
                    on_sale: 0,
                    not_on_store: Vec::new(),
                    not_loaded: Vec::new(),
                    degraded: false,
                    store_gaps: None,
                    caveats: vec![
                        "Your Steam wishlist is private; make game details public in Steam's privacy settings to see it here."
                            .to_owned(),
                    ],
                });
            }
            Some(error) => return Err(error),
        }
        let (mut ids, _) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        let cap = self.config.candidate_cap;
        let mut sorted_wishlist = personal.wishlist.clone();
        sorted_wishlist.sort_by(|a, b| {
            (a.priority == 0)
                .cmp(&(b.priority == 0))
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| b.added_at.cmp(&a.added_at))
                .then_with(|| a.app_id.cmp(&b.app_id))
        });
        let considered = &sorted_wishlist[..sorted_wishlist.len().min(cap)];
        let candidate_ids: Vec<AppId> = considered.iter().map(|w| w.app_id).collect();
        ids.extend(candidate_ids.iter().copied());
        let mut fetched = self.fetch_apps(ids, &personal.region, &NoProgress).await?;
        // The wishlist itself loaded; if nothing at all could be loaded (not
        // even cached library pages), fail with the upstream error. Otherwise
        // return the wishlist view with `not_loaded` listing the missing items.
        if !personal.wishlist.is_empty()
            && let Some(error) = fetched.total_failure()
        {
            return Err(error);
        }
        let now = self.clock.now();
        let owned_ids = personal.owned_ids();
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);
        let unresolved: Vec<AppId> = fetched.unresolved.iter().copied().collect();
        let mut view = wishlist_view(&WishlistInput {
            wishlist: considered,
            owned: &personal.owned,
            apps: &fetched.apps,
            taste: &taste,
            memories: &personal.memories,
            now,
            limit,
            stale: &fetched.stale,
            unresolved: &unresolved,
        });
        // The list and its prices are worth showing without the library;
        // the personal parts (ownership, taste fit) are then unknown.
        view.degraded = personal.library_failure.is_some() || fetched.degraded(&owned_ids);
        view.store_gaps = fetched.gaps(&owned_ids);
        view.total = personal.wishlist.len() as u32;
        if considered.len() < personal.wishlist.len() {
            view.caveats.push(format!(
                "Only the first {cap} of {} wishlist entries were looked up.",
                personal.wishlist.len()
            ));
        }
        let mut caveats = fetched.caveats(&owned_ids, now);
        caveats.append(&mut view.caveats);
        caveats.extend(personal.caveats);
        view.caveats = caveats;
        Ok(view)
    }

    async fn deals(&self, user: SteamId, request: &DealRequest) -> Result<DealSet> {
        let mut personal = self.personal(user).await?;
        // Without the library, deals for games the user owns could not be
        // told apart from the rest: no answer is better than that one.
        if let Some(error) = personal.library_failure.take() {
            return Err(error);
        }
        // A server without a key has the store front and nothing else.
        // Asked for the wishlist alone, it says what is missing.
        if !request.include_store
            && let Some(error) = personal.no_key.take()
        {
            return Err(error);
        }
        let no_key = personal.no_key.is_some();
        let mut caveats = personal.caveats.clone();
        if no_key {
            caveats.push(no_key_caveat(UNFILTERED));
            if request.include_wishlist {
                caveats.extend(keyless_sources_caveat(&["wishlist"]));
            }
        }
        let (featured, featured_failure) = self
            .featured(&personal.region, request.include_store, &mut caveats)
            .await?;
        // The missing key is not an outage of the wishlist: it has its
        // own caveat, and trying again will not bring the wishlist back.
        let wishlist_failure = personal.wishlist_failure.take().filter(|error| {
            request.include_wishlist
                && !matches!(error, Error::PrivateProfile | Error::NotConfigured(_))
        });
        let mut degraded = no_key || wishlist_failure.is_some() || featured_failure.is_some();
        // Every source that was asked for failed: that is an error, not an
        // empty list of deals.
        let wishlist_down = !request.include_wishlist || wishlist_failure.is_some() || no_key;
        let store_down = !request.include_store || featured_failure.is_some();
        if wishlist_down
            && store_down
            && let Some(error) = wishlist_failure.or(featured_failure)
        {
            return Err(error);
        }

        let owned: BTreeSet<AppId> = personal.owned.iter().map(|g| g.app_id).collect();
        let mut sorted_wishlist = personal.wishlist.clone();
        sorted_wishlist.sort_by(|a, b| {
            (a.priority == 0)
                .cmp(&(b.priority == 0))
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| b.added_at.cmp(&a.added_at))
                .then_with(|| a.app_id.cmp(&b.app_id))
        });
        let wished: Vec<AppId> = if request.include_wishlist {
            unique(
                sorted_wishlist
                    .iter()
                    .map(|w| w.app_id)
                    .filter(|id| !owned.contains(id)),
            )
        } else {
            Vec::new()
        };
        let store_ids: Vec<AppId> = unique(
            featured
                .released_ids()
                .into_iter()
                .filter(|id| !owned.contains(id)),
        );
        let cap = self.config.candidate_cap;
        let total_unique = unique(wished.iter().chain(&store_ids).copied()).len();
        let candidates: Vec<AppId> = if wished.is_empty() {
            store_ids.into_iter().take(cap).collect()
        } else if store_ids.is_empty() {
            wished.into_iter().take(cap).collect()
        } else {
            let half = cap / 2;
            let wish_share = wished
                .len()
                .min(half.max(cap.saturating_sub(store_ids.len())));
            let store_share = cap.saturating_sub(wish_share);
            let mut chosen = Vec::with_capacity(cap.min(total_unique));
            let mut seen = BTreeSet::new();
            for id in wished.iter().copied().take(wish_share) {
                if seen.insert(id) {
                    chosen.push(id);
                }
            }
            let mut store_added = 0;
            for id in store_ids {
                if store_added >= store_share {
                    break;
                }
                if seen.insert(id) {
                    chosen.push(id);
                    store_added += 1;
                }
            }
            for id in wished.into_iter().skip(wish_share) {
                if chosen.len() >= cap {
                    break;
                }
                if seen.insert(id) {
                    chosen.push(id);
                }
            }
            chosen
        };
        if candidates.len() < total_unique {
            caveats.push(format!(
                "Only {} of {total_unique} candidate deals were looked up.",
                candidates.len()
            ));
        }
        let (mut ids, _) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        ids.extend(candidates.iter().copied());
        let mut fetched = self.fetch_apps(ids, &personal.region, &NoProgress).await?;
        if let Some(error) = fetched.candidate_failure(&candidates) {
            return Err(error);
        }
        let now = self.clock.now();
        let owned_ids = personal.owned_ids();
        degraded |= fetched.degraded(&owned_ids);
        caveats.extend(fetched.caveats(&owned_ids, now));
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);

        let no_history = BTreeMap::new();
        let mut input = DealInput {
            owned: &personal.owned,
            wishlist: &personal.wishlist,
            featured: &featured,
            apps: &fetched.apps,
            taste: &taste,
            memories: &personal.memories,
            price_history: &no_history,
            request,
            now,
            stale: &fetched.stale,
        };
        let worth_checking = history_candidates(&input, self.config.price_history_lookups);
        let histories = self
            .deal_histories(worth_checking, &personal.region, &mut caveats)
            .await?;
        input.price_history = &histories;
        let mut set = deals(&input);
        if no_key {
            set.caveats.retain(|caveat| !caveat.starts_with(NO_TASTE));
        }
        caveats.append(&mut set.caveats);
        set.caveats = caveats;
        set.degraded = degraded;
        set.store_gaps = fetched.gaps(&owned_ids);
        Ok(set)
    }

    async fn recommend(
        &self,
        user: SteamId,
        request: &RecommendRequest,
        progress: &dyn ProgressSink,
    ) -> Result<RecommendationSet> {
        let now = self.clock.now();
        let (personal, log) = futures_util::join!(
            self.personal(user),
            self.memories
                .recommendations_since(user, now.saturating_sub(DISMISSED_WINDOW_SECONDS)),
        );
        let mut personal = personal?;
        // A library that failed to load is not an empty library. Going on
        // would recommend games the user owns and call their taste
        // unknown, so the outage is reported as what it is.
        if let Some(error) = personal.library_failure.take() {
            return Err(error);
        }
        // A server without a key can recommend from the store and from
        // nothing else: a request for the backlog or the wishlist alone
        // says what is missing.
        let store_wanted = wants_store(request);
        if !store_wanted && let Some(error) = personal.no_key.take() {
            return Err(error);
        }
        let no_key = personal.no_key.is_some();
        let mut caveats = personal.caveats.clone();
        if no_key {
            caveats.push(no_key_caveat(UNFILTERED));
            let mut left_out = Vec::new();
            if wants_backlog(request) {
                left_out.push("backlog");
            }
            if wants_wishlist(request) {
                left_out.push("wishlist");
            }
            caveats.extend(keyless_sources_caveat(&left_out));
        }
        // The log only prevents repeats; losing it is worth a caveat, not
        // the whole answer.
        let (log, log_failure) = tolerate(log)?;
        if let Some(error) = log_failure {
            tracing::warn!(%error, "the recommendation log could not be read");
            caveats.push(
                "The record of earlier recommendations could not be read, so some of these may have been shown before."
                    .to_owned(),
            );
        }
        let (featured, featured_failure) = self
            .featured(&personal.region, store_wanted, &mut caveats)
            .await?;
        // The missing key is not an outage of the wishlist: it has its
        // own caveat, and trying again will not bring the wishlist back.
        let wishlist_failure = personal.wishlist_failure.take().filter(|error| {
            wants_wishlist(request)
                && !matches!(error, Error::PrivateProfile | Error::NotConfigured(_))
        });
        let mut degraded = no_key || wishlist_failure.is_some() || featured_failure.is_some();

        let plan = plan_candidates(&PlanInput {
            owned: &personal.owned,
            wishlist: &personal.wishlist,
            featured: &featured,
            memories: &personal.memories,
            log: &log,
            request,
            now,
            cap: self.config.candidate_cap,
        });
        // Nothing to choose from because sources failed (not because the
        // user has nothing): an error, not an empty list.
        if plan.ids.is_empty()
            && plan.backlog.is_empty()
            && let Some(error) = wishlist_failure.or(featured_failure)
        {
            return Err(error);
        }
        let (mut ids, covers_all) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);

        // The backlog is ranked whole from what the catalog already has;
        // upstream lookups go to what it cannot answer. Candidates of
        // the other sources that are fresh in the cache cost nothing, and
        // what they do not spend of the cap the backlog may.
        let of_interest = unique(ids.iter().chain(&plan.ids).chain(&plan.backlog).copied());
        let known = self.known(&of_interest, &personal.region).await?;
        let free = {
            let fresh: BTreeSet<AppId> = known
                .found
                .iter()
                .filter(|page| !page.stale)
                .map(|page| page.app.app_id)
                .chain(known.missing.iter().copied())
                .collect();
            plan.ids.iter().filter(|id| fresh.contains(id)).count()
        };
        let no_stale = StalePages::new();
        let ranked = if plan.backlog.is_empty() {
            Vec::new()
        } else {
            let known_apps: Vec<StoreApp> =
                known.found.iter().map(|page| page.app.clone()).collect();
            let early = TasteModel::build(&personal.owned, &known_apps, &personal.memories, now);
            prerank_backlog(&RecommendInput {
                owned: &personal.owned,
                wishlist: &personal.wishlist,
                featured: &featured,
                apps: &known_apps,
                taste: &early,
                memories: &personal.memories,
                log: &log,
                request,
                now,
                coverage: early.coverage(true),
                stale: &no_stale,
            })
        };
        let backlog_plan = plan_backlog(&BacklogPlanInput {
            pool: &plan.backlog,
            owned: &personal.owned,
            cached: &known.found,
            missing: &known.missing,
            ranked: &ranked,
            budget: plan.backlog_budget + free,
            now,
        });
        let candidate_ids: Vec<AppId> = plan.ids.iter().chain(&backlog_plan.ids).copied().collect();
        ids.extend(plan.ids);
        ids.extend(backlog_plan.ids);
        let mut fetched = self.fetch_apps(ids, &personal.region, progress).await?;
        if let Some(error) = fetched.candidate_failure(&candidate_ids) {
            return Err(error);
        }
        let owned_ids = personal.owned_ids();
        degraded |= fetched.degraded(&owned_ids);
        caveats.extend(fetched.caveats(&owned_ids, now));
        caveats.extend(plan.caveats);
        // How much of the backlog has been examined, in this call or an
        // earlier one: a page, or the knowledge that there is none.
        let backlog = wants_backlog(request).then(|| {
            let examined: BTreeSet<AppId> = known
                .found
                .iter()
                .map(|page| page.app.app_id)
                .chain(known.missing.iter().copied())
                .chain(fetched.apps.iter().map(|app| app.app_id))
                .chain(fetched.missing.iter().copied())
                .collect();
            let shown = plan.backlog_shown;
            let looked_at = plan
                .backlog
                .iter()
                .filter(|id| examined.contains(id))
                .count();
            BacklogCoverage {
                examined: (looked_at + shown) as u32,
                total: (plan.backlog.len() + shown) as u32,
            }
        });
        caveats.extend(backlog.and_then(backlog_caveat));

        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);
        // Incomplete means pages this answer needed could not be loaded.
        // Looking at the most played games only is the design of the
        // quick analysis, and is reported as `sampled`.
        let mut coverage = taste.coverage(fetched.unresolved.is_empty());
        if !covers_all {
            coverage.sampled = sampled(&personal.owned, self.config.quick_analysis_games);
        }
        let mut set = recommend(&RecommendInput {
            owned: &personal.owned,
            wishlist: &personal.wishlist,
            featured: &featured,
            apps: &fetched.apps,
            taste: &taste,
            memories: &personal.memories,
            log: &log,
            request,
            now,
            coverage,
            stale: &fetched.stale,
        });
        set.backlog = backlog;
        set.store_gaps = fetched.gaps(&owned_ids);
        let shown: Vec<RecommendationLogEntry> = set
            .items
            .iter()
            .map(|item| RecommendationLogEntry {
                app_id: item.game.app_id,
                at: now,
                outcome: RecommendationOutcome::Shown,
            })
            .collect();
        if !shown.is_empty() {
            // The answer is already computed; failing to record it must
            // not take it away from the user.
            match self.memories.log_recommendations(user, &shown).await {
                Ok(()) => {}
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    tracing::warn!(%error, "the shown recommendations could not be recorded");
                    caveats.push(
                        "These recommendations could not be recorded, so they may be repeated next time."
                            .to_owned(),
                    );
                }
            }
        }
        if no_key {
            set.caveats.retain(|caveat| !caveat.starts_with(NO_TASTE));
        }
        caveats.append(&mut set.caveats);
        set.caveats = caveats;
        set.degraded = degraded;
        Ok(set)
    }

    async fn remember(&self, user: SteamId, memory: NewMemory) -> Result<SavedMemory> {
        let text = validate_text(&memory.text)?;
        self.check_expiry(memory.expires_at)?;
        let rule = match memory.rule {
            Some(rule) => Some(self.checked_rule(user, rule).await?),
            None => None,
        };
        let checked = NewMemory {
            text,
            rule,
            ..memory
        };
        let dismissed = dismissed_app(checked.rule.as_ref());
        let saved = self.memories.save(user, checked).await?;
        self.note_dismissal(user, dismissed).await?;
        Ok(saved)
    }

    async fn memories(&self, user: SteamId, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        self.memories.list(user, filter).await
    }

    async fn update_memory(
        &self,
        user: SteamId,
        id: &MemoryId,
        patch: MemoryPatch,
    ) -> Result<Option<Memory>> {
        let text = patch.text.as_deref().map(validate_text).transpose()?;
        if let Some(expires_at) = patch.expires_at {
            self.check_expiry(expires_at)?;
        }
        let rule = match patch.rule {
            Some(Some(rule)) => Some(Some(self.checked_rule(user, rule).await?)),
            other => other,
        };
        let checked = MemoryPatch {
            text,
            rule,
            expires_at: patch.expires_at,
        };
        let dismissed = dismissed_app(checked.rule.as_ref().and_then(Option::as_ref));
        let updated = self.memories.update(user, id, checked).await?;
        if updated.is_some() {
            self.note_dismissal(user, dismissed).await?;
        }
        Ok(updated)
    }

    async fn forget(&self, user: SteamId, id: &MemoryId) -> Result<Option<Memory>> {
        self.memories.delete(user, id).await
    }

    async fn forget_everything(&self, user: SteamId) -> Result<u64> {
        self.memories.delete_all(user).await
    }
}

impl SteamAdvisor {
    /// The store front lists, or empty lists plus a caveat when they
    /// cannot be loaded. Skipped entirely when the caller does not want
    /// store games.
    async fn featured(
        &self,
        region: &Region,
        wanted: bool,
        caveats: &mut Vec<String>,
    ) -> Result<(FeaturedLists, Option<Error>)> {
        if !wanted {
            return Ok((FeaturedLists::default(), None));
        }
        let (featured, failure) = tolerate(self.catalog.featured(region).await)?;
        if let Some(error) = &failure {
            tracing::warn!(%error, "the store's featured lists could not be loaded");
            caveats.push(format!(
                "The store's featured lists could not be loaded ({}), so store games are not included.",
                outage(error)
            ));
        }
        Ok((featured, failure))
    }

    /// Records that the user turned down a game we had recommended, so it
    /// stays away for the dismissal window even if the memory is later
    /// forgotten. Only games that were actually shown are recorded. The
    /// memory is already saved at this point, so a log failure is logged
    /// and otherwise ignored; cancellation still propagates.
    async fn note_dismissal(&self, user: SteamId, app: Option<AppId>) -> Result<()> {
        let Some(app) = app else {
            return Ok(());
        };
        let now = self.clock.now();
        let since = now.saturating_sub(DISMISSED_WINDOW_SECONDS);
        let (log, failure) = tolerate(self.memories.recommendations_since(user, since).await)?;
        let was_shown = log
            .iter()
            .any(|entry| entry.app_id == app && entry.outcome == RecommendationOutcome::Shown);
        let mut failure = failure;
        if was_shown {
            let entry = RecommendationLogEntry {
                app_id: app,
                at: now,
                outcome: RecommendationOutcome::Dismissed,
            };
            let (_, failed) = tolerate(self.memories.log_recommendations(user, &[entry]).await)?;
            failure = failure.or(failed);
        }
        if let Some(error) = failure {
            tracing::warn!(%error, %app, "a dismissed recommendation could not be recorded");
        }
        Ok(())
    }

    /// Price history of the deals worth checking, fetched concurrently.
    /// Lookups that fail are skipped; one caveat says so.
    async fn deal_histories(
        &self,
        apps: Vec<AppId>,
        region: &Region,
        caveats: &mut Vec<String>,
    ) -> Result<BTreeMap<AppId, PriceHistory>> {
        let lookups = join_all(apps.iter().map(|app| self.history_status(*app, region))).await;
        let mut histories = BTreeMap::new();
        let mut problem: Option<String> = None;
        for (app, lookup) in apps.into_iter().zip(lookups) {
            match lookup? {
                HistoryLookup::Found(history) => {
                    histories.insert(app, *history);
                }
                HistoryLookup::Unknown => {}
                HistoryLookup::NotConfigured => {
                    problem.get_or_insert_with(|| {
                        "No price tracker is configured, so historic lows are not checked."
                            .to_owned()
                    });
                }
                HistoryLookup::Unavailable => {
                    problem.get_or_insert_with(|| {
                        "The price tracker could not be reached for some games, so historic lows may be missing."
                            .to_owned()
                    });
                }
            }
        }
        caveats.extend(problem);
        Ok(histories)
    }
}
