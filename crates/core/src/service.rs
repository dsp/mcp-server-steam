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
//! - **Optional upstreams** (the price tracker, parts of the store
//!   metadata) degrade the same way.
//! - **What the use case is about** does fail it: `library` needs the
//!   library, `game` needs the game.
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
    AppKind, FeaturedLists, OwnedGame, Platforms, PriceHistory, Region, SearchHit, StoreApp,
    UnixSeconds, WishlistItem,
};
use crate::output::{
    BuyAdvice, DealRequest, DealSet, GameCard, GameReport, LibraryPage, LibraryQuery, Ownership,
    ProfileOverview, RecentActivity, RecommendRequest, RecommendationSet, TasteProfile,
    WishlistView,
};
use crate::ports::{Catalog, Clock, MemoryStore, PlayerData, PriceHistoryProvider};
use crate::recommend::{
    DISMISSED_WINDOW_SECONDS, PlanInput, RecommendInput, backlog_sample, plan_candidates,
    recommend, review_share, wants_store, wants_wishlist,
};
use crate::taste::TasteModel;
use crate::text::percent;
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
    /// How many backlog games are looked up to find "similar games you
    /// already own" for buy advice and game reports.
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
    fn card(&self, app: &StoreApp) -> GameCard {
        let mut card = GameCard::from_store(app);
        card.owned = self.owned_game(app.app_id).map(Ownership::from);
        card.on_wishlist = self.wishes(app.app_id);
        card
    }
}

/// Store metadata that was looked up, and what went wrong on the way.
#[derive(Default)]
struct Fetched {
    apps: Vec<StoreApp>,
    /// The first failure of a batch; the other batches are still used.
    failure: Option<Error>,
}

impl Fetched {
    fn caveat(&self) -> Option<String> {
        self.failure.as_ref().map(|error| {
            format!(
                "Store pages could not be loaded for some games ({}); the answer is based on the rest.",
                outage(error)
            )
        })
    }

    /// The failure, when it left nothing at all to work with.
    fn total_failure(&mut self) -> Option<Error> {
        if self.apps.is_empty() {
            self.failure.take()
        } else {
            None
        }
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

/// What to do when a store lookup comes back without an app. Today that
/// means the app does not exist; every such decision goes through here so
/// that a catalog that can tell "does not exist" from "could not be
/// looked up" changes one place.
fn absent_app(app: AppId) -> Error {
    Error::NotFound(format!("app {app}"))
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
    /// none. When the profile cannot be loaded the default is used and
    /// the caveat says so; cancellation is never swallowed.
    async fn region(&self, user: SteamId) -> Result<(Region, Option<String>)> {
        let fallback = self.config.default_region.clone();
        if self.config.region_is_explicit {
            return Ok((fallback, None));
        }
        let summary = match self.players.player_summary(user).await {
            Ok(summary) => summary,
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) => {
                tracing::warn!(%error, "the player summary could not be loaded for the store region");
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
        let library = match &library_failure {
            None => LibraryAccess::Available,
            Some(error) => {
                if !matches!(error, Error::PrivateProfile) {
                    tracing::warn!(%error, "the Steam library could not be loaded");
                }
                let (access, caveat) = library_caveat(error);
                caveats.push(caveat);
                access
            }
        };
        if let Some(error) = wishlist_failure
            .as_ref()
            .filter(|error| !matches!(error, Error::PrivateProfile))
        {
            tracing::warn!(%error, "the Steam wishlist could not be loaded");
        }
        caveats.extend(wishlist_failure.as_ref().map(wishlist_caveat));
        caveats.extend(region_caveat);
        Ok(Personal {
            region,
            owned,
            library,
            wishlist,
            library_failure: library_failure.filter(|e| !matches!(e, Error::PrivateProfile)),
            wishlist_failure,
            memories: memories?,
            caveats,
        })
    }

    /// Looks up store metadata in batches, a few at a time, reporting
    /// progress after each batch. A failed batch is recorded and skipped.
    async fn fetch_apps(
        &self,
        ids: Vec<AppId>,
        region: &Region,
        progress: &dyn ProgressSink,
    ) -> Result<Fetched> {
        let ids = unique(ids);
        let total = ids.len() as u64;
        let mut fetched = Fetched::default();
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
        while let Some((count, result)) = batches.next().await {
            done += count;
            match result {
                Ok(apps) => fetched.apps.extend(apps),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    tracing::warn!(%error, "a store metadata batch failed");
                    fetched.failure.get_or_insert(error);
                }
            }
            progress.report(done, total, LOADING_MESSAGE);
        }
        Ok(fetched)
    }

    /// One catalog call, with the number of apps it asked for.
    async fn fetch_batch(
        &self,
        batch: Vec<AppId>,
        region: &Region,
    ) -> (u64, Result<Vec<StoreApp>>) {
        (batch.len() as u64, self.catalog.apps(&batch, region).await)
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
        let mut played: Vec<&OwnedGame> = owned.iter().filter(|g| g.is_played()).collect();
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

    /// Backlog games to look up for "you already own something similar":
    /// recent tries and games from series the user has played first, then
    /// a selection of the rest that changes daily (see
    /// [`backlog_sample`]). A large backlog is therefore sampled, not
    /// scanned, and the sample is not simply the newest store entries.
    fn backlog_ids(&self, owned: &[OwnedGame]) -> Vec<AppId> {
        backlog_sample(owned, self.clock.now(), self.config.backlog_scan)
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
        let app = self
            .catalog
            .app(app_id, &region)
            .await?
            .ok_or_else(|| absent_app(app_id))?;
        Ok(Rule::GameFeedback {
            app_id,
            name: sanitize_name(&app.name),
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
        let fetched = self.fetch_apps(ids, &region, progress).await?;
        let complete = covers_all && fetched.failure.is_none();
        if fetched.apps.is_empty()
            && let Some(error) = fetched.failure
        {
            return Err(error);
        }
        let model = TasteModel::build(&owned, &fetched.apps, &memories, self.clock.now());
        Ok(model.profile(library::stats(&owned), complete, PROFILE_LIKES))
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
        let (apps, _) = tolerate(self.catalog.apps(&ids, &region).await)?;
        Ok(hits
            .iter()
            .take(limit)
            .map(|hit| {
                let mut card = match apps.iter().find(|app| app.app_id == hit.app_id) {
                    Some(app) => GameCard::from_store(app),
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
        let store = self
            .catalog
            .app(app, &personal.region)
            .await?
            .ok_or_else(|| absent_app(app))?;
        let (mut ids, _) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        ids.extend(self.backlog_ids(&personal.owned));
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
            self.fetch_apps(ids, &personal.region, &NoProgress),
        );
        let (history, fetched) = (history?, fetched?);
        let (achievements, _) = tolerate(achievements)?;
        let now = self.clock.now();
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);

        let mut caveats = personal.caveats.clone();
        caveats.extend(fetched.caveat());
        caveats.extend(history.caveat());
        if personal.library == LibraryAccess::Available && !taste.is_usable() {
            caveats
                .push("Too few played games to judge how well this game fits your taste.".into());
        }
        let feedback = personal.memories.iter().find(|memory| {
            matches!(&memory.rule, Some(Rule::GameFeedback { app_id, .. }) if *app_id == app)
        });
        Ok(GameReport {
            game: personal.card(&store),
            recent_review_percent: review_share(store.recent_reviews.as_ref())
                .map(|(ratio, _)| percent(ratio)),
            achievements,
            feedback: feedback.cloned(),
            price_history: match history {
                HistoryLookup::Found(history) => Some(*history),
                _ => None,
            },
            taste: taste.is_usable().then(|| taste.taste_match(&store)),
            caveats,
            metacritic: store.metacritic,
            genres: store.genres,
            features: store.features,
            developers: store.developers,
            publishers: store.publishers,
        })
    }

    async fn buy_advice(&self, user: SteamId, apps: &[AppId]) -> Result<Vec<BuyAdvice>> {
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
        let stores = self
            .catalog
            .apps(&unique(apps.iter().copied()), region)
            .await?;
        let find = |id: &AppId| stores.iter().find(|store| store.app_id == *id);
        if let Some(unknown) = apps.iter().find(|id| find(id).is_none()) {
            return Err(absent_app(*unknown));
        }

        let (mut ids, _) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        ids.extend(self.backlog_ids(&personal.owned));
        let (fetched, histories) = futures_util::join!(
            self.fetch_apps(ids, region, &NoProgress),
            join_all(apps.iter().map(|id| self.history_status(*id, region))),
        );
        let fetched = fetched?;
        let now = self.clock.now();
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);

        let mut advice = Vec::with_capacity(apps.len());
        for (id, history) in apps.iter().zip(histories) {
            let history = history?;
            let Some(store) = find(id) else { continue };
            let owns_base_game = store
                .parent_app
                .filter(|_| personal.library == LibraryAccess::Available)
                .map(|parent| personal.owned_game(parent).is_some());
            let mut item = advise(&AdviceInput {
                app: store,
                owned: personal.owned_game(*id),
                on_wishlist: personal.wishes(*id),
                owns_base_game,
                taste: &taste,
                library: personal.library,
                memories: &personal.memories,
                price_history: history.status(),
                now,
            });
            item.missing.extend(fetched.caveat());
            advice.push(item);
        }
        Ok(advice)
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
                    degraded: false,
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
        ids.extend(personal.wishlist.iter().take(cap).map(|w| w.app_id));
        let mut fetched = self.fetch_apps(ids, &personal.region, &NoProgress).await?;
        // The wishlist itself loaded; without a single store page there is
        // still nothing to show.
        if !personal.wishlist.is_empty()
            && let Some(error) = fetched.total_failure()
        {
            return Err(error);
        }
        let now = self.clock.now();
        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);
        let considered = &personal.wishlist[..personal.wishlist.len().min(cap)];
        let mut view = wishlist_view(&WishlistInput {
            wishlist: considered,
            owned: &personal.owned,
            apps: &fetched.apps,
            taste: &taste,
            memories: &personal.memories,
            now,
            limit,
        });
        // The list and its prices are worth showing without the library;
        // the personal parts (ownership, taste fit) are then unknown.
        view.degraded = personal.library_failure.is_some() || fetched.failure.is_some();
        view.total = personal.wishlist.len() as u32;
        if considered.len() < personal.wishlist.len() {
            view.caveats.push(format!(
                "Only the first {cap} of {} wishlist entries were looked up.",
                personal.wishlist.len()
            ));
        }
        view.caveats.extend(fetched.caveat());
        view.caveats.extend(personal.caveats);
        Ok(view)
    }

    async fn deals(&self, user: SteamId, request: &DealRequest) -> Result<DealSet> {
        let mut personal = self.personal(user).await?;
        // Without the library, deals for games the user owns could not be
        // told apart from the rest: no answer is better than that one.
        if let Some(error) = personal.library_failure.take() {
            return Err(error);
        }
        let mut caveats = personal.caveats.clone();
        let (featured, featured_failure) = self
            .featured(&personal.region, request.include_store, &mut caveats)
            .await?;
        let wishlist_failure = personal
            .wishlist_failure
            .take()
            .filter(|error| request.include_wishlist && !matches!(error, Error::PrivateProfile));
        let mut degraded = wishlist_failure.is_some() || featured_failure.is_some();
        // Every source that was asked for failed: that is an error, not an
        // empty list of deals.
        let wishlist_down = !request.include_wishlist || wishlist_failure.is_some();
        let store_down = !request.include_store || featured_failure.is_some();
        if wishlist_down
            && store_down
            && let Some(error) = wishlist_failure.or(featured_failure)
        {
            return Err(error);
        }

        let owned: BTreeSet<AppId> = personal.owned.iter().map(|g| g.app_id).collect();
        let wished = personal.wishlist.iter().map(|w| w.app_id);
        let candidates = wished
            .filter(|_| request.include_wishlist)
            .chain(featured.released_ids())
            .filter(|id| !owned.contains(id))
            .take(self.config.candidate_cap);
        let (mut ids, _) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        let candidates: Vec<AppId> = candidates.collect();
        let any_candidates = !candidates.is_empty();
        ids.extend(candidates);
        let mut fetched = self.fetch_apps(ids, &personal.region, &NoProgress).await?;
        if any_candidates && let Some(error) = fetched.total_failure() {
            return Err(error);
        }
        degraded |= fetched.failure.is_some();
        caveats.extend(fetched.caveat());
        let now = self.clock.now();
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
        };
        let worth_checking = history_candidates(&input, self.config.price_history_lookups);
        let histories = self
            .deal_histories(worth_checking, &personal.region, &mut caveats)
            .await?;
        input.price_history = &histories;
        let mut set = deals(&input);
        caveats.append(&mut set.caveats);
        set.caveats = caveats;
        set.degraded = degraded;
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
        let mut caveats = personal.caveats.clone();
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
        let store_wanted = wants_store(request);
        let (featured, featured_failure) = self
            .featured(&personal.region, store_wanted, &mut caveats)
            .await?;
        let wishlist_failure = personal
            .wishlist_failure
            .take()
            .filter(|error| wants_wishlist(request) && !matches!(error, Error::PrivateProfile));
        let mut degraded = wishlist_failure.is_some() || featured_failure.is_some();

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
            && let Some(error) = wishlist_failure.or(featured_failure)
        {
            return Err(error);
        }
        let (mut ids, covers_all) =
            self.evidence_ids(&personal.owned, &personal.memories, AnalysisDepth::Quick);
        let any_candidates = !plan.ids.is_empty();
        ids.extend(plan.ids);
        let mut fetched = self.fetch_apps(ids, &personal.region, progress).await?;
        if any_candidates && let Some(error) = fetched.total_failure() {
            return Err(error);
        }
        degraded |= fetched.failure.is_some();
        caveats.extend(fetched.caveat());
        caveats.extend(plan.caveats);

        let taste = TasteModel::build(&personal.owned, &fetched.apps, &personal.memories, now);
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
            coverage: taste.coverage(covers_all && fetched.failure.is_none()),
        });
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
