//! The recommendation pipeline: pool, filter, score, diversify, explain.
//!
//! # Pool
//!
//! Steam has no "similar games" or "recommended for you" API, so the pool
//! is what can be enumerated: the user's **backlog** (owned, under two
//! hours, not played in the last two weeks), their **wishlist** (not
//! owned) and the games currently **featured** on the store front (not
//! owned). The `similar` source ranks that same pool by similarity to the
//! named games.
//!
//! # Which candidates are looked up
//!
//! Store data costs one lookup per game and a request has a budget of
//! them, so [`plan_candidates`] decides what to look up from what is
//! already in hand. First it removes what could never be shown: games
//! shown in the last three weeks, dismissed ones, games the user rated
//! and games a memory refuses. Only then is the budget applied, so
//! nothing that would be dropped anyway takes a slot.
//!
//! The wishlist and the store lists are looked up as far as their share
//! of the budget goes. The backlog is different, because it can hold
//! thousands of games and what was learned about it keeps: the catalog
//! remembers every page it fetched. [`plan_backlog`] therefore ranks the
//! **whole** backlog from the pages already in the cache
//! ([`prerank_backlog`], the same score as the final ranking) and spends
//! the budget of upstream lookups on what the cache cannot answer:
//!
//! 1. the best-ranked cached games whose page has expired, so that what
//!    is shown rests on a current page;
//! 2. backlog games that were **never looked up**, in the order of
//!    [`choose_backlog`]: games from series the user has played and games
//!    tried recently first, then the rest;
//! 3. with what is left, the oldest cached pages, so the cache stays warm.
//!
//! Each call therefore examines another part of a large backlog, a great
//! unplayed game is ranked first from the call that examines it on, and
//! once everything has been examined the coverage stays complete. Pages
//! that are still fresh in the cache cost nothing and are all candidates.
//! The answer says how much of the backlog has been examined so far.
//!
//! # Score
//!
//! A candidate's score is a weighted mean of the components that apply to
//! the request, times 100:
//!
//! | Component        | Weight | Applies when                            |
//! |------------------|--------|-----------------------------------------|
//! | taste fit        | 0.70   | the taste model is usable               |
//! | review quality   | 0.30   | always                                  |
//! | popularity       | 0.10   | the taste model is usable               |
//! | requested traits | 0.35   | the request names `include_traits`      |
//! | similarity       | 1.00   | the request names `similar_to`          |
//! | taste fit        | 0.20   | fallback: taste model not usable        |
//! | popularity       | 0.25   | fallback: taste model not usable        |
//!
//! Review quality is a Wilson lower bound ([`crate::quality`]). Two
//! bonuses are then added, so that they can only ever lift a game:
//!
//! - **deal**: up to 8 points for a game that costs money and is
//!   discounted, growing with the discount and full at 75% off;
//! - **wishlist**: 4 points for being wishlisted plus up to 3 for its
//!   rank (`3 / sqrt(rank)`).
//!
//! # Diversity
//!
//! The list is picked greedily by maximal marginal relevance: each pick
//! maximises `score − 35 × (similarity to the closest game already
//! picked)`. Afterwards every requested source that has a reasonable
//! candidate gets at least one slot. The list is presented in the order
//! it was picked: the best game first and each further pick the best that
//! is unlike the ones before it. Sorting the picks by raw score afterwards
//! would put look-alikes next to each other again and end a long list in
//! a run of near-identical games. (A "similar to" request is listed most
//! alike first: likeness is what it asks for.)

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::constraints::{Constraints, Evaluation};
use crate::ids::AppId;
use crate::library::{is_backlog, played_recently};
use crate::memory::{
    GameVerdict, Memory, MemoryId, RecommendationLogEntry, RecommendationOutcome, Rule, Sentiment,
};
use crate::model::{
    AppKind, FeaturedLists, OwnedGame, Price, ReviewSummary, StoreApp, StoreList, UnixSeconds,
    WishlistItem,
};
use crate::output::{
    BacklogCoverage, Coverage, Exclusion, GameCard, Ownership, RecommendRequest, Recommendation,
    RecommendationSet, RecommendationSource, hours,
};
use crate::ports::{CatalogApp, StalePages};
use crate::quality::{popularity, quality};
use crate::taste::{FitScore, NO_TASTE, TasteModel, TraitVector};
use crate::text::{self, DAY, count, money, percent};
use crate::traits::{SubjectMatcher, extract};

/// How long a shown game stays out of new lists. Three weeks is long
/// enough for "what should I play this weekend" asked on consecutive
/// weekends to bring something new, and short enough that a good
/// candidate comes back while it is still relevant.
pub const REPEAT_WINDOW_SECONDS: i64 = 21 * DAY;

/// How long a dismissed game stays out. Half a year: a dismissal is a
/// decision, but tastes and games (patches, price) change eventually.
pub const DISMISSED_WINDOW_SECONDS: i64 = 180 * DAY;

/// Most recommendations one call returns, whatever the request asks.
pub const MAX_RECOMMENDATIONS: usize = 25;

/// Most exclusions reported, so transparency does not drown the answer.
pub const MAX_EXCLUSIONS: usize = 5;

/// Taste fit dominates: the point of the product is advice for *this*
/// user, and fit is the only component that knows them.
const W_FIT: f64 = 0.70;

/// Review quality is the strongest signal that does not depend on the
/// user: a perfect fit that players dislike is still a bad suggestion.
/// At 0.30 against 0.70, a ten-point gap in fit outweighs a twenty-point
/// gap in quality.
const W_QUALITY: f64 = 0.30;

/// Traits the caller asks for describe the current mood. They weigh a
/// little more than review quality and half as much as long-term taste.
const W_REQUEST: f64 = 0.35;

/// In "games like X" requests similarity to X leads: it weighs as much
/// as fit and quality together, so it makes up half of the score.
const W_SIMILARITY: f64 = 1.00;

/// Weight of the fit when the taste model is unusable. The fit then only
/// reflects explicit memories, which still deserve a say.
const W_FIT_UNPROVEN: f64 = 0.20;

/// Weight of popularity in the fallback: without knowledge of the user,
/// widely played games are the safer suggestion.
const W_POPULARITY: f64 = 0.25;

/// Weight of popularity when the taste model is usable. Small: it
/// settles ties between equally fitting, equally rated games in favour
/// of the one many people have played (a 96% rating from a few hundred
/// reviews says less than 91% from ninety thousand, beyond what the
/// Wilson bound already takes off), and cannot lift a worse fit over a
/// better one by more than a few points.
const W_REACH: f64 = 0.10;

/// Points a game at the deepest discount gains. A discount nudges
/// between comparable games; eight points cannot lift a poor fit over a
/// good one. It is a bonus rather than a weighted component so that a
/// full-price game is never ranked below a game the user already owns
/// merely for costing money.
const DEAL_BONUS: f64 = 8.0;

/// Discount at which the deal bonus is full. Steam discounts past 75%
/// are common for old games and say little more than "old".
const FULL_DEAL_PERCENT: f64 = 75.0;

/// Points a wishlisted game gains: wishlisting is the user saying "I
/// want this", worth a few points but not a different league.
const WISHLIST_BONUS: f64 = 4.0;

/// Extra points for the top-ranked wishlist entry, shrinking with rank.
const WISHLIST_PRIORITY_BONUS: f64 = 3.0;

/// Points an identical twin of an already picked game loses: about the
/// gap between a strong match and a neutral, well-reviewed game. Games
/// sharing half of their weighted traits lose 17. This breaks up a run
/// of sequels and editions without replacing strong matches by
/// irrelevant games.
const DIVERSITY_PENALTY: f64 = 35.0;

/// Points a candidate loses when a saved rule could not be checked for it
/// (no Steam Deck rating, no reviews). Enough to rank it behind an equal
/// candidate that verifiably satisfies the rule, never enough to hide a
/// clearly better match.
const UNVERIFIED_PENALTY: f64 = 5.0;

/// Least score for a candidate to be given its source's guaranteed slot.
const REPRESENTATIVE_MIN_SCORE: f64 = 45.0;

/// How far below the weakest pick a source's best candidate may score
/// and still be given a slot.
const REPRESENTATIVE_SLACK: f64 = 20.0;

/// Sizes of the explanations.
const MAX_REASONS: usize = 6;
const MAX_CAUTIONS: usize = 4;
const NAMED_TRAITS: usize = 3;

/// Review share from which reviews are a reason, and below which a caution.
const GOOD_REVIEW_RATIO: f64 = 0.80;
const MIXED_REVIEW_RATIO: f64 = 0.70;

/// Fewest reviews for the share to be quoted as a reason.
const MIN_REVIEWS_FOR_REASON: u32 = 50;

/// Fewest recent reviews for a recent trend to be mentioned, and how
/// many points below the overall share counts as "clearly worse".
pub(crate) const MIN_RECENT_REVIEWS: u32 = 30;
pub(crate) const RECENT_DROP: f64 = 0.15;

/// Everything the pipeline needs, fetched beforehand.
#[derive(Debug, Clone)]
pub struct RecommendInput<'a> {
    pub owned: &'a [OwnedGame],
    pub wishlist: &'a [WishlistItem],
    pub featured: &'a FeaturedLists,
    /// Store data of the candidates and of the apps named in
    /// `similar_to`. Apps that are neither are ignored.
    pub apps: &'a [StoreApp],
    pub taste: &'a TasteModel,
    pub memories: &'a [Memory],
    /// Recent recommendation log, any order.
    pub log: &'a [RecommendationLogEntry],
    pub request: &'a RecommendRequest,
    pub now: UnixSeconds,
    /// How much of the library the taste model saw; passed through.
    pub coverage: Coverage,
    /// Which of `apps` are older copies of their store page, served
    /// because the store could not be reached. Their prices are not
    /// current.
    pub stale: &'a StalePages,
}

/// Which parts of the pool a request draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Origins {
    backlog: bool,
    wishlist: bool,
    store: bool,
    /// Rank by similarity to the apps in `similar_to`.
    similar: bool,
}

impl Origins {
    /// Empty sources mean backlog, wishlist and store. `similar_to`
    /// implies the similar mode; the similar source without `similar_to`
    /// has nothing to compare against and is ignored.
    fn resolve(request: &RecommendRequest) -> Origins {
        let asked = |source| request.sources.contains(&source);
        let all = !(asked(RecommendationSource::Backlog)
            || asked(RecommendationSource::Wishlist)
            || asked(RecommendationSource::Store));
        Origins {
            backlog: all || asked(RecommendationSource::Backlog),
            wishlist: all || asked(RecommendationSource::Wishlist),
            store: all || asked(RecommendationSource::Store),
            similar: !request.similar_to.is_empty(),
        }
    }

    fn enabled(self, source: RecommendationSource) -> bool {
        match source {
            RecommendationSource::Backlog => self.backlog,
            RecommendationSource::Wishlist => self.wishlist,
            RecommendationSource::Store => self.store,
            RecommendationSource::Similar => self.similar,
        }
    }
}

const POOL_SOURCES: [RecommendationSource; 3] = [
    RecommendationSource::Wishlist,
    RecommendationSource::Store,
    RecommendationSource::Backlog,
];

/// True when an owned game belongs to the backlog pool: barely played
/// and not something the user is in the middle of right now.
fn in_backlog_pool(game: &OwnedGame, now: UnixSeconds) -> bool {
    is_backlog(game) && !played_recently(game, now)
}

/// How long after its last launch a barely played game counts as
/// "recently tried". Steam does not say when a game was bought; a short
/// first session in the last three months is the nearest signal that it
/// is a recent acquisition the user still has in mind.
const RECENTLY_TRIED_SECONDS: i64 = 90 * DAY;

/// Playtime from which a game's name makes its sequels and spin-offs
/// worth looking up first: ten hours is past trying a game out.
const SERIES_MIN_MINUTES: u32 = 10 * 60;

/// Share of the backlog's lookups reserved for the priority group
/// (recent tries and sequels). The other half rotates through the rest,
/// so the priority group cannot crowd out coverage of a large backlog.
const BACKLOG_PRIORITY_SHARE: usize = 2;

/// Share of the daily rotation window that an arc of the backlog ring is
/// expected to fill, in percent. At 85, an arc overflowing its window is
/// a three-in-a-thousand event for a window of 120 games or more.
const ROTATION_FILL_PERCENT: usize = 85;

/// Share of the backlog's upstream lookups that may go to refreshing
/// expired pages of the best-ranked cached games while there are still
/// games that were never looked up. The other half explores.
const BACKLOG_REFRESH_SHARE: usize = 2;

/// Everything [`plan_candidates`] decides from, all of it in hand before
/// any store lookup.
#[derive(Debug, Clone, Copy)]
pub struct PlanInput<'a> {
    pub owned: &'a [OwnedGame],
    pub wishlist: &'a [WishlistItem],
    pub featured: &'a FeaturedLists,
    pub memories: &'a [Memory],
    /// Recent recommendation log, any order.
    pub log: &'a [RecommendationLogEntry],
    pub request: &'a RecommendRequest,
    pub now: UnixSeconds,
    /// Most candidates to look up.
    pub cap: usize,
}

/// The apps whose store data [`recommend`] needs for a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidatePlan {
    /// Wishlist and store candidates followed by the ids named in
    /// `similar_to`: all of them are looked up.
    pub ids: Vec<AppId>,
    /// One sentence per source that was cut short by the cap, and one
    /// about games left out for having been shown recently.
    pub caveats: Vec<String>,
    /// Every backlog game that could be a candidate, in app-id order.
    /// Which of them are looked up is decided by [`plan_backlog`], once
    /// it is known what the cache already holds.
    pub backlog: Vec<AppId>,
    /// The backlog's share of the cap: how many upstream lookups it may
    /// spend when every id in `ids` needs one too.
    pub backlog_budget: usize,
    /// Backlog games left out of `backlog` for having been recommended
    /// recently. They were examined when they were shown, and count as
    /// such in what the answer says about backlog coverage.
    pub backlog_shown: usize,
}

/// What the recommendation log and the memories rule out before any
/// lookup is spent on a game.
struct Ruled {
    /// Shown inside the repeat window (empty when repeats are allowed).
    recent: BTreeSet<AppId>,
    /// Dismissed inside the dismissal window.
    dismissed: BTreeSet<AppId>,
    /// Games the user has given any verdict on.
    rated: BTreeSet<AppId>,
    /// Rated "not interested" or "disliked": never recommended.
    refused: BTreeSet<AppId>,
}

impl Ruled {
    fn new(memories: &[Memory], log: &[RecommendationLogEntry], now: UnixSeconds) -> Self {
        let (mut rated, mut refused) = (BTreeSet::new(), BTreeSet::new());
        for (app, memory) in live_feedback(memories, now) {
            rated.insert(app);
            if refusal(memory).is_some() {
                refused.insert(app);
            }
        }
        Ruled {
            recent: logged(log, now, REPEAT_WINDOW_SECONDS, false),
            dismissed: logged(log, now, DISMISSED_WINDOW_SECONDS, true),
            rated,
            refused,
        }
    }
}

/// The feedback memory in force for each rated game: of several live
/// memories on one game, a temporary one before a lasting one, then the
/// most recently updated.
fn live_feedback(memories: &[Memory], now: UnixSeconds) -> BTreeMap<AppId, &Memory> {
    let mut live: Vec<&Memory> = memories.iter().filter(|m| m.is_active(now)).collect();
    live.sort_by(|a, b| a.precedence().cmp(&b.precedence()));
    live.into_iter()
        .filter_map(|memory| match &memory.rule {
            Some(Rule::GameFeedback { app_id, .. }) => Some((*app_id, memory)),
            _ => None,
        })
        .collect()
}

/// The name the user gave feedback under and why the game is never
/// recommended, when the memory says "not interested" or "disliked".
fn refusal(memory: &Memory) -> Option<(&str, &'static str)> {
    match &memory.rule {
        Some(Rule::GameFeedback { name, verdict, .. }) => match verdict {
            GameVerdict::NotInterested => {
                Some((name, "You said you are not interested in this game."))
            }
            GameVerdict::Disliked => Some((name, "You said you disliked this game.")),
            GameVerdict::Loved | GameVerdict::Liked | GameVerdict::Mixed => None,
        },
        _ => None,
    }
}

/// App ids logged with (or without) the dismissed outcome inside a window.
fn logged(
    log: &[RecommendationLogEntry],
    now: UnixSeconds,
    window: i64,
    dismissed: bool,
) -> BTreeSet<AppId> {
    log.iter()
        .filter(|e| (e.outcome == RecommendationOutcome::Dismissed) == dismissed)
        .filter(|e| now.saturating_sub(e.at) <= window)
        .map(|e| e.app_id)
        .collect()
}

/// "3 games were left out for having been recommended in the last 21
/// days; set allow_repeats to include them."
fn repeat_caveat(repeats: usize) -> String {
    let games = if repeats == 1 {
        "game was"
    } else {
        "games were"
    };
    format!(
        "{repeats} {games} left out for having been recommended in the last {} days; set allow_repeats to include them.",
        REPEAT_WINDOW_SECONDS / DAY
    )
}

/// Chooses which candidates to look up, at most `cap` of them.
///
/// Looking up store data is the expensive part of a recommendation, and a
/// backlog can hold thousands of games. So everything that can be decided
/// without a lookup is decided first: games shown in the last weeks,
/// dismissed games and games the user has already rated never take a
/// slot. Each requested source then gets an equal share of the cap; what
/// one source does not use goes to the others. Within a source: the
/// wishlist in the user's priority order and the store lists interleaved.
/// The backlog is returned whole with its share of the cap; see
/// [`plan_backlog`].
pub fn plan_candidates(input: &PlanInput<'_>) -> CandidatePlan {
    let (request, now) = (input.request, input.now);
    let origins = Origins::resolve(request);
    let ruled = Ruled::new(input.memories, input.log, now);
    let owned_ids: BTreeSet<AppId> = input.owned.iter().map(|g| g.app_id).collect();
    let named: BTreeSet<AppId> = request.similar_to.iter().copied().collect();
    let repeat = |id: &AppId| !request.allow_repeats && ruled.recent.contains(id);
    let open = |id: &AppId| !named.contains(id) && !ruled.dismissed.contains(id);
    let buyable = |id: &AppId| open(id) && !owned_ids.contains(id) && !ruled.refused.contains(id);
    let mut repeats: BTreeSet<AppId> = BTreeSet::new();
    let mut fresh = |ids: Vec<AppId>| -> Vec<AppId> {
        let (again, new): (Vec<AppId>, Vec<AppId>) = ids.into_iter().partition(&repeat);
        repeats.extend(again);
        new
    };

    let mut wished: Vec<&WishlistItem> = input
        .wishlist
        .iter()
        .filter(|w| buyable(&w.app_id))
        .collect();
    wished.sort_by(|a, b| wishlist_order(a, b));
    let wished: Vec<AppId> = wished.iter().map(|w| w.app_id).collect();
    let store: Vec<AppId> = input
        .featured
        .released_ids()
        .into_iter()
        .filter(buyable)
        .collect();
    let mut backlog: Vec<&OwnedGame> = input
        .owned
        .iter()
        .filter(|g| in_backlog_pool(g, now) && open(&g.app_id) && !ruled.rated.contains(&g.app_id))
        .collect();
    backlog.sort_by_key(|g| g.app_id);
    backlog.dedup_by_key(|g| g.app_id);

    let wished = if origins.wishlist {
        fresh(wished)
    } else {
        Vec::new()
    };
    let store = if origins.store {
        fresh(store)
    } else {
        Vec::new()
    };
    let mut backlog_shown = 0;
    if origins.backlog {
        let all = backlog.len();
        let ids: BTreeSet<AppId> = fresh(backlog.iter().map(|g| g.app_id).collect())
            .into_iter()
            .collect();
        backlog.retain(|g| ids.contains(&g.app_id));
        backlog_shown = all - backlog.len();
    } else {
        backlog.clear();
    }

    let sizes = [
        (RecommendationSource::Wishlist, wished.len()),
        (RecommendationSource::Store, store.len()),
        (RecommendationSource::Backlog, backlog.len()),
    ];
    let active: Vec<(RecommendationSource, usize)> = sizes
        .into_iter()
        .filter(|(source, _)| origins.enabled(*source))
        .collect();
    let taken = allocate(&active, input.cap);
    let share = |source| {
        taken
            .iter()
            .find(|(s, _)| *s == source)
            .map_or(0, |(_, count)| *count)
    };

    let mut plan = CandidatePlan {
        backlog: backlog.iter().map(|g| g.app_id).collect(),
        backlog_budget: share(RecommendationSource::Backlog),
        backlog_shown,
        ..CandidatePlan::default()
    };
    let picks = [
        (
            RecommendationSource::Wishlist,
            &wished[..share(RecommendationSource::Wishlist)],
            wished.len(),
        ),
        (
            RecommendationSource::Store,
            &store[..share(RecommendationSource::Store)],
            store.len(),
        ),
    ];
    for (source, ids, available) in picks {
        for id in ids {
            if !plan.ids.contains(id) {
                plan.ids.push(*id);
            }
        }
        if ids.len() >= available {
            continue;
        }
        plan.caveats.push(format!(
            "Only {} of {available} {} candidates were considered to keep the request fast.",
            ids.len(),
            source_name(source)
        ));
    }
    if !repeats.is_empty() {
        plan.caveats.push(repeat_caveat(repeats.len()));
    }
    for id in &request.similar_to {
        if !plan.ids.contains(id) {
            plan.ids.push(*id);
        }
    }
    plan
}

/// True when a request draws on the store's featured lists, so they are
/// worth fetching.
pub fn wants_store(request: &RecommendRequest) -> bool {
    Origins::resolve(request).store
}

/// True when a request draws on the wishlist.
pub fn wants_wishlist(request: &RecommendRequest) -> bool {
    Origins::resolve(request).wishlist
}

/// True when a request draws on the backlog.
pub fn wants_backlog(request: &RecommendRequest) -> bool {
    Origins::resolve(request).backlog
}

/// Every backlog game of a library, in app-id order: what buy advice
/// compares a game against to find "you already own something similar".
pub fn backlog_ids(owned: &[OwnedGame]) -> Vec<AppId> {
    let mut ids: Vec<AppId> = owned
        .iter()
        .filter(|g| is_backlog(g))
        .map(|g| g.app_id)
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// What [`plan_backlog`] decides from.
#[derive(Debug, Clone, Copy)]
pub struct BacklogPlanInput<'a> {
    /// The backlog games that could be candidates
    /// ([`CandidatePlan::backlog`]).
    pub pool: &'a [AppId],
    pub owned: &'a [OwnedGame],
    /// Pages of pool games that are already in the cache, of any age.
    pub cached: &'a [CatalogApp],
    /// Pool games the store is known to have no page for.
    pub missing: &'a [AppId],
    /// Cached pool games, best candidate first ([`prerank_backlog`]).
    pub ranked: &'a [AppId],
    /// Most upstream lookups to spend.
    pub budget: usize,
    pub now: UnixSeconds,
}

/// Which backlog games to look up for one request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BacklogPlan {
    /// Games to ask the catalog for. Those whose page is fresh in the
    /// cache cost nothing; at most `budget` of the others are included.
    pub ids: Vec<AppId>,
    /// How many of `ids` are expected to need an upstream lookup.
    pub lookups: usize,
}

/// Decides which backlog games to look up, given what the cache already
/// knows: every game with a fresh page (free), then within `budget`
/// upstream lookups the best-ranked games whose page has expired, games
/// never looked up, and finally the oldest pages.
///
/// While games remain that were never looked up, refreshing gets at most
/// half of the budget, so that a large backlog is examined completely
/// over a few calls whatever the state of the cache. A catalog without a
/// cache knows nothing, and every call then explores: the unknown games
/// are chosen as [`choose_backlog`] describes, which walks through them
/// day by day.
pub fn plan_backlog(input: &BacklogPlanInput<'_>) -> BacklogPlan {
    let pool: BTreeSet<AppId> = input.pool.iter().copied().collect();
    let cached: BTreeMap<AppId, &CatalogApp> = input
        .cached
        .iter()
        .filter(|page| pool.contains(&page.app.app_id))
        .map(|page| (page.app.app_id, page))
        .collect();
    let missing: BTreeSet<AppId> = input.missing.iter().copied().collect();
    let expired = |id: &AppId| cached.get(id).is_some_and(|page| page.stale);

    // Fresh pages are free: all of them are candidates.
    let mut ids: Vec<AppId> = cached
        .iter()
        .filter(|(_, page)| !page.stale)
        .map(|(id, _)| *id)
        .collect();
    let mut chosen: BTreeSet<AppId> = ids.iter().copied().collect();

    let mut unknown: Vec<&OwnedGame> = input
        .owned
        .iter()
        .filter(|g| pool.contains(&g.app_id))
        .filter(|g| !cached.contains_key(&g.app_id) && !missing.contains(&g.app_id))
        .collect();
    unknown.sort_by_key(|g| g.app_id);
    unknown.dedup_by_key(|g| g.app_id);

    let mut left = input.budget;
    let refresh_cap = if unknown.is_empty() {
        left
    } else {
        left / BACKLOG_REFRESH_SHARE
    };
    let refresh: Vec<AppId> = input
        .ranked
        .iter()
        .copied()
        .filter(|id| expired(id))
        .take(refresh_cap)
        .collect();
    left -= refresh.len();
    let (explore, _) = choose_backlog(&unknown, input.owned, input.now, left.min(unknown.len()));
    left -= explore.len();
    let mut oldest: Vec<(UnixSeconds, AppId)> = cached
        .iter()
        .filter(|(id, page)| page.stale && !refresh.contains(id))
        .map(|(id, page)| (page.fetched_at, *id))
        .collect();
    oldest.sort_unstable();
    let upkeep = oldest.into_iter().take(left).map(|(_, id)| id);

    let mut lookups = 0;
    for id in refresh.iter().copied().chain(explore).chain(upkeep) {
        if chosen.insert(id) {
            ids.push(id);
            lookups += 1;
        }
    }
    BacklogPlan { ids, lookups }
}

/// "412 of 1,154 backlog games have been examined so far; the rest will
/// be examined over the next calls." Nothing when all were.
pub fn backlog_caveat(coverage: BacklogCoverage) -> Option<String> {
    (coverage.examined < coverage.total).then(|| {
        format!(
            "{} of {} backlog games have been examined so far; the rest will be examined over the next calls, and what was examined is kept.",
            count(coverage.examined),
            count(coverage.total)
        )
    })
}

/// The backlog candidates among `input.apps` that would pass screening,
/// best first, by the score the final ranking uses. Used on pages from
/// the cache, of any age, to decide which backlog games are worth a
/// current page.
pub fn prerank_backlog(input: &RecommendInput<'_>) -> Vec<AppId> {
    let pipeline = Pipeline::new(input);
    let mut ignored = Vec::new();
    let mut kept: Vec<Candidate> = pipeline
        .pool()
        .into_iter()
        .filter(|candidate| candidate.origin == RecommendationSource::Backlog)
        .filter(|candidate| matches!(pipeline.screen(candidate, &mut ignored), Screening::Keep))
        .collect();
    kept.sort_by(rank_order);
    kept.iter().map(|candidate| candidate.app.app_id).collect()
}

/// Ranked wishlist entries first, in rank order; unranked ones after,
/// most recently added first.
fn wishlist_order(a: &WishlistItem, b: &WishlistItem) -> Ordering {
    let rank = |item: &WishlistItem| (item.priority == 0, item.priority);
    rank(a)
        .cmp(&rank(b))
        .then_with(|| b.added_at.cmp(&a.added_at))
        .then_with(|| a.app_id.cmp(&b.app_id))
}

/// Splits `cap` between sources of the given sizes: an equal share each,
/// then leftovers in list order.
fn allocate(
    sizes: &[(RecommendationSource, usize)],
    cap: usize,
) -> Vec<(RecommendationSource, usize)> {
    let share = cap.checked_div(sizes.len()).unwrap_or(0);
    let mut taken: Vec<(RecommendationSource, usize)> = sizes
        .iter()
        .map(|(source, size)| (*source, (*size).min(share)))
        .collect();
    let mut spare = cap.saturating_sub(taken.iter().map(|(_, count)| count).sum());
    for ((_, size), (_, count)) in sizes.iter().zip(&mut taken) {
        let extra = (size - *count).min(spare);
        *count += extra;
        spare -= extra;
    }
    taken
}

/// Picks `budget` backlog games to look up, using only what is known
/// before any lookup.
///
/// Half of the budget goes to a **priority group**, best first:
///
/// 1. games from a series the user has played for ten hours or more,
///    judged by name ("Hades II" after "Hades"), most-played series
///    first;
/// 2. games tried within the last three months, most recent first (the
///    nearest thing to "recently bought" that Steam reports).
///
/// The other half **rotates**: the remaining games sit at fixed
/// pseudo-random positions on a ring (a hash of the app id, so neither
/// store age nor the alphabet decides). The ring is cut into as many
/// arcs as it takes to look at everything, and each day reads from the
/// start of the next arc. Asking on consecutive days therefore walks
/// through the whole backlog, and asking twice on one day gives the same
/// games. Because a game's position depends on nothing but its id, games
/// leaving the backlog (shown, played, rated) do not move the others,
/// and the walk does not skip anything on their account.
///
/// Returns the chosen ids and the number of days one full pass takes.
fn choose_backlog(
    backlog: &[&OwnedGame],
    owned: &[OwnedGame],
    now: UnixSeconds,
    budget: usize,
) -> (Vec<AppId>, u64) {
    if budget >= backlog.len() {
        return (backlog.iter().map(|g| g.app_id).collect(), 1);
    }
    let series = played_series(owned);
    let mut priority: Vec<(u8, i64, AppId)> = backlog
        .iter()
        .filter_map(|game| {
            let stem = series_stem(&game.name);
            let played = series
                .iter()
                .filter(|(known, _)| continues_series(&stem, known))
                .map(|(_, minutes)| *minutes)
                .max();
            let tried = game.last_played.filter(|at| {
                game.playtime_minutes > 0 && now.saturating_sub(*at) <= RECENTLY_TRIED_SECONDS
            });
            match (played, tried) {
                (Some(minutes), _) => Some((0, -i64::from(minutes), game.app_id)),
                (None, Some(at)) => Some((1, -at, game.app_id)),
                (None, None) => None,
            }
        })
        .collect();
    priority.sort_unstable();
    priority.truncate(budget / BACKLOG_PRIORITY_SHARE);
    let mut chosen: Vec<AppId> = priority.into_iter().map(|(_, _, id)| id).collect();

    let mut rest: Vec<AppId> = backlog
        .iter()
        .map(|g| g.app_id)
        .filter(|id| !chosen.contains(id))
        .collect();
    rest.sort_by_key(|id| (scatter(id.0), *id));
    let window = budget - chosen.len();
    if window == 0 || rest.is_empty() {
        return (chosen, 1);
    }
    // Arcs are sized a little under the window: positions are random, so
    // an arc holds more games than the average now and then, and what
    // does not fit in the window would be skipped on every pass.
    let per_arc = (window * ROTATION_FILL_PERCENT / 100).max(1);
    let arcs = u64::try_from(rest.len().div_ceil(per_arc))
        .unwrap_or(u64::MAX)
        .max(1);
    let day = now.div_euclid(DAY).unsigned_abs() % arcs;
    let arc_start = (u64::MAX / arcs).saturating_mul(day);
    let first = rest.partition_point(|id| scatter(id.0) < arc_start);
    chosen.extend(rest.iter().cycle().skip(first).take(window.min(rest.len())));
    (chosen, arcs)
}

/// A fixed pseudo-random position for an app id (the SplitMix64
/// finaliser). Deterministic everywhere; unrelated to store age.
fn scatter(id: u32) -> u64 {
    let mut x = u64::from(id).wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Words that mark an entry or edition of a series rather than name it.
const EDITION_WORDS: &[&str] = &[
    "the",
    "a",
    "of",
    "and",
    "edition",
    "remastered",
    "remaster",
    "definitive",
    "complete",
    "goty",
    "enhanced",
    "deluxe",
    "ultimate",
    "anniversary",
    "collection",
    "hd",
    "redux",
    "ii",
    "iii",
    "iv",
    "v",
    "vi",
    "vii",
    "viii",
    "ix",
    "x",
];

/// The words that name a game's series: lower-case words of the title
/// without numbers, numerals and edition words. "Dark Souls III" and
/// "DARK SOULS: Remastered" both give `["dark", "souls"]`.
fn series_stem(name: &str) -> Vec<String> {
    name.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|word| !word.is_empty())
        .filter(|word| !word.chars().all(|c| c.is_ascii_digit()))
        .filter(|word| !EDITION_WORDS.contains(&word.as_str()))
        .collect()
}

/// Series stems of the games played for ten hours or more, with the
/// playtime of the most played entry.
fn played_series(owned: &[OwnedGame]) -> Vec<(Vec<String>, u32)> {
    let mut series: BTreeMap<Vec<String>, u32> = BTreeMap::new();
    for game in owned
        .iter()
        .filter(|g| g.playtime_minutes >= SERIES_MIN_MINUTES)
    {
        let stem = series_stem(&game.name);
        if is_distinctive(&stem) {
            let minutes = series.entry(stem).or_default();
            *minutes = (*minutes).max(game.playtime_minutes);
        }
    }
    series.into_iter().collect()
}

/// A stem names a series only when it is more than one short word:
/// "Hades" and "Dark Souls" do, "Go" or "It" do not.
fn is_distinctive(stem: &[String]) -> bool {
    stem.len() >= 2 || stem.first().is_some_and(|word| word.chars().count() >= 4)
}

/// True when a title continues a played series: its stem starts with the
/// whole stem of the played game.
fn continues_series(stem: &[String], played: &[String]) -> bool {
    stem.len() >= played.len() && stem[..played.len()] == *played
}

fn source_name(source: RecommendationSource) -> &'static str {
    match source {
        RecommendationSource::Backlog => "backlog",
        RecommendationSource::Wishlist => "wishlist",
        RecommendationSource::Store => "store",
        RecommendationSource::Similar => "similar",
    }
}

/// How a store list is named in a sentence.
pub(crate) fn list_name(list: StoreList) -> &'static str {
    match list {
        StoreList::Specials => "specials",
        StoreList::TopSellers => "top sellers",
        StoreList::NewReleases => "new releases",
        StoreList::ComingSoon => "coming soon",
        StoreList::MostPlayed => "most played",
    }
}

/// A game named in `similar_to`, with its trait vector.
struct Anchor<'a> {
    app: &'a StoreApp,
    vector: TraitVector,
}

/// How a candidate relates to the closest anchor.
#[derive(Debug, Clone)]
struct Likeness {
    name: String,
    similarity: f64,
    shared: Vec<String>,
}

/// One game in the pool with everything computed about it.
struct Candidate<'a> {
    app: &'a StoreApp,
    origin: RecommendationSource,
    owned: Option<&'a OwnedGame>,
    wish: Option<&'a WishlistItem>,
    fit: FitScore,
    /// The saved rules checked against this candidate.
    rules: Evaluation,
    vector: TraitVector,
    /// Display names of the candidate's traits that match `include_traits`.
    requested: Vec<String>,
    likeness: Option<Likeness>,
    score: f64,
    /// The score without `Avoid` memories: how strong a candidate an
    /// exclusion removed.
    potential: f64,
}

impl Candidate<'_> {
    /// The price the user would pay now, if the game costs money at all.
    fn payable(&self) -> Option<&Price> {
        if self.owned.is_some() || self.app.is_free {
            return None;
        }
        self.app.price.as_ref().filter(|p| p.final_cents > 0)
    }
}

/// Request-wide state shared by every step.
struct Pipeline<'a> {
    input: &'a RecommendInput<'a>,
    origins: Origins,
    owned: BTreeMap<AppId, &'a OwnedGame>,
    wishlist: BTreeMap<AppId, &'a WishlistItem>,
    constraints: Constraints,
    include: Vec<SubjectMatcher>,
    exclude: Vec<SubjectMatcher>,
    anchors: Vec<Anchor<'a>>,
    dismissed: BTreeSet<AppId>,
    recent: BTreeSet<AppId>,
}

/// What screening decided about a candidate.
enum Screening {
    Keep,
    /// Removed by a memory or a request filter; worth reporting.
    Exclude(Exclusion),
    /// Shown recently; left out to avoid repeating.
    Repeat,
    /// Not something to recommend at all (dismissed, cannot be bought).
    Drop,
}

/// Produces ranked, explained recommendations from pre-fetched inputs.
pub fn recommend(input: &RecommendInput<'_>) -> RecommendationSet {
    let pipeline = Pipeline::new(input);
    let mut caveats = pipeline.opening_caveats();
    let (mut eligible, mut excluded, mut repeats) = (Vec::new(), Vec::new(), 0_usize);
    for candidate in pipeline.pool() {
        match pipeline.screen(&candidate, &mut caveats) {
            Screening::Keep => eligible.push(candidate),
            Screening::Exclude(exclusion) => excluded.push((candidate.potential, exclusion)),
            Screening::Repeat => repeats += 1,
            Screening::Drop => {}
        }
    }

    let limit = input.request.limit.clamp(1, MAX_RECOMMENDATIONS);
    let selected = select(eligible, limit, pipeline.origins);
    let cutoff = if selected.len() < limit {
        0.0
    } else {
        selected
            .iter()
            .map(|c| c.score)
            .fold(f64::INFINITY, f64::min)
    };
    if repeats > 0 {
        caveats.push(repeat_caveat(repeats));
    }
    if selected.is_empty() {
        caveats.push("No candidate passed the filters.".to_owned());
    }

    let mut excluded = strongest_exclusions(excluded, cutoff);
    let room = MAX_EXCLUSIONS.saturating_sub(excluded.len());
    let set_aside: Vec<Exclusion> = pipeline
        .set_aside()
        .into_iter()
        .filter(|refused| excluded.iter().all(|e| e.app_id != refused.app_id))
        .take(room)
        .collect();
    excluded.extend(set_aside);

    RecommendationSet {
        items: selected.iter().map(|c| pipeline.explain(c)).collect(),
        excluded,
        notes: notes(input.memories, input.now),
        coverage: input.coverage.clone(),
        backlog: None,
        degraded: false,
        store_gaps: None,
        caveats,
    }
}

/// Active memories without a rule: guidance the engine cannot apply.
pub fn notes(memories: &[Memory], now: UnixSeconds) -> Vec<Memory> {
    memories
        .iter()
        .filter(|m| m.rule.is_none() && m.is_active(now))
        .cloned()
        .collect()
}

/// The exclusions worth reporting: those that would have made the list,
/// memory-driven ones first, then by how strong the candidate was.
fn strongest_exclusions(mut excluded: Vec<(f64, Exclusion)>, cutoff: f64) -> Vec<Exclusion> {
    excluded.retain(|(potential, _)| *potential >= cutoff);
    excluded.sort_by(|a, b| {
        b.1.memory_id
            .is_some()
            .cmp(&a.1.memory_id.is_some())
            .then_with(|| b.0.total_cmp(&a.0))
            .then_with(|| a.1.name.cmp(&b.1.name))
            .then_with(|| a.1.app_id.cmp(&b.1.app_id))
    });
    excluded
        .into_iter()
        .take(MAX_EXCLUSIONS)
        .map(|(_, exclusion)| exclusion)
        .collect()
}

impl<'a> Pipeline<'a> {
    fn new(input: &'a RecommendInput<'a>) -> Self {
        let request = input.request;
        let matchers = |subjects: &[String]| -> Vec<SubjectMatcher> {
            subjects
                .iter()
                .map(|s| SubjectMatcher::new(s))
                .filter(|m| !m.canonical().is_empty())
                .collect()
        };
        let anchors = request
            .similar_to
            .iter()
            .filter_map(|id| input.apps.iter().find(|app| app.app_id == *id))
            .map(|app| Anchor {
                app,
                vector: input.taste.vector(app),
            })
            .collect();
        let logged = |window: i64, dismissed: bool| logged(input.log, input.now, window, dismissed);
        Pipeline {
            input,
            origins: Origins::resolve(request),
            owned: input.owned.iter().map(|g| (g.app_id, g)).collect(),
            wishlist: input.wishlist.iter().map(|w| (w.app_id, w)).collect(),
            constraints: Constraints::compile(input.memories, input.now),
            include: matchers(&request.include_traits),
            exclude: matchers(&request.exclude_traits),
            anchors,
            dismissed: logged(DISMISSED_WINDOW_SECONDS, true),
            recent: logged(REPEAT_WINDOW_SECONDS, false),
        }
    }

    /// Caveats that hold for the request as a whole.
    fn opening_caveats(&self) -> Vec<String> {
        let request = self.input.request;
        let mut caveats = Vec::new();
        if self.origins.similar {
            caveats.push(
                "Steam has no similarity API: the similar games are ranked from your backlog, your wishlist and the games currently featured on the store, not from the whole catalogue."
                    .to_owned(),
            );
        } else if request.sources.contains(&RecommendationSource::Similar) {
            caveats
                .push("The similar source needs app ids in similar_to; it was ignored.".to_owned());
        }
        for id in &request.similar_to {
            if !self.anchors.iter().any(|anchor| anchor.app.app_id == *id) {
                caveats.push(format!(
                    "No store data for app {id} named in similar_to; it was ignored."
                ));
            }
        }
        if !self.input.taste.is_usable() {
            caveats.push(format!(
                "{NO_TASTE}; the ranking relies on review quality and popularity."
            ));
        } else if self.input.taste.is_narrow() {
            caveats.push(
                "Nearly all of your play time is in one or two games, so the taste profile is narrow: the fit says how close a game is to those, not how broad your taste is."
                    .to_owned(),
            );
        }
        caveats
    }

    /// Where a store app enters the pool, if it does.
    fn origin(&self, app: &StoreApp) -> Option<RecommendationSource> {
        if self.input.request.similar_to.contains(&app.app_id) {
            return None;
        }
        if let Some(game) = self.owned.get(&app.app_id) {
            // A game the user has given a verdict on is not backlog: they
            // know it, whatever the playtime counter says.
            let rated = self.input.taste.feedback(app.app_id).is_some();
            let pooled = self.origins.backlog && in_backlog_pool(game, self.input.now) && !rated;
            return pooled.then_some(RecommendationSource::Backlog);
        }
        if self.origins.wishlist && self.wishlist.contains_key(&app.app_id) {
            return Some(RecommendationSource::Wishlist);
        }
        let featured = self.input.featured.list_of(app.app_id).is_some();
        (self.origins.store && featured).then_some(RecommendationSource::Store)
    }

    /// Games the planner never looked up because the user refused them
    /// ("not interested", "disliked"), which a requested source would
    /// otherwise have offered. Reported from the memory alone, so that a
    /// refusal costs no lookup and is still accounted for.
    fn set_aside(&self) -> Vec<Exclusion> {
        let input = self.input;
        let featured: BTreeSet<AppId> = input.featured.released_ids().into_iter().collect();
        let looked_up: BTreeSet<AppId> = input.apps.iter().map(|app| app.app_id).collect();
        live_feedback(input.memories, input.now)
            .into_iter()
            .filter(|(id, _)| !looked_up.contains(id) && !input.request.similar_to.contains(id))
            .filter(|(id, _)| match self.owned.get(id) {
                Some(game) => self.origins.backlog && in_backlog_pool(game, input.now),
                None => {
                    (self.origins.wishlist && self.wishlist.contains_key(id))
                        || (self.origins.store && featured.contains(id))
                }
            })
            .filter_map(|(id, memory)| {
                let (name, reason) = refusal(memory)?;
                let name = match self.owned.get(&id) {
                    Some(game) if name.is_empty() => game.name.clone(),
                    _ if name.is_empty() => format!("App {id}"),
                    _ => name.to_owned(),
                };
                Some(Exclusion {
                    app_id: id,
                    name,
                    reason: reason.to_owned(),
                    memory_id: Some(memory.id.clone()),
                })
            })
            .collect()
    }

    /// Every candidate in the pool, each app once, in app-id order.
    fn pool(&self) -> Vec<Candidate<'a>> {
        let unique: BTreeMap<AppId, &StoreApp> = self
            .input
            .apps
            .iter()
            .map(|app| (app.app_id, app))
            .collect();
        unique
            .into_values()
            .filter(|app| app.kind == AppKind::Game)
            .filter_map(|app| Some(self.candidate(app, self.origin(app)?)))
            .collect()
    }

    fn candidate(&self, app: &'a StoreApp, origin: RecommendationSource) -> Candidate<'a> {
        let traits = extract(app);
        let requested = self
            .include
            .iter()
            .filter_map(|matcher| traits.iter().find(|t| matcher.matches(&t.name)))
            .map(|t| t.name.clone())
            .collect();
        let vector = self.input.taste.vector(app);
        let owned = self.owned.get(&app.app_id).copied();
        let mut candidate = Candidate {
            app,
            origin,
            owned,
            wish: self.wishlist.get(&app.app_id).copied(),
            fit: self.input.taste.score(app),
            rules: self.constraints.evaluate(app, owned.is_some()),
            likeness: self.likeness(&vector),
            vector,
            requested,
            score: 0.0,
            potential: 0.0,
        };
        candidate.score = self.score(&candidate, candidate.fit.score);
        candidate.potential = self.score(&candidate, candidate.fit.unblocked_score);
        candidate
    }

    /// The anchor a candidate resembles most.
    fn likeness(&self, vector: &TraitVector) -> Option<Likeness> {
        self.anchors
            .iter()
            .map(|anchor| (anchor, vector.similarity(&anchor.vector)))
            .fold(None, |best: Option<(&Anchor, f64)>, current| match best {
                Some(held) if held.1 >= current.1 => Some(held),
                _ => Some(current),
            })
            .map(|(anchor, similarity)| Likeness {
                name: anchor.app.name.clone(),
                similarity,
                shared: vector.shared(&anchor.vector, NAMED_TRAITS),
            })
    }

    /// The weighted mean of the components that apply, on 0..=100, plus
    /// the deal and wishlist bonuses.
    fn score(&self, candidate: &Candidate, fit: u8) -> f64 {
        let fit = f64::from(fit) / 100.0;
        let reviews = candidate.app.reviews.as_ref();
        let mut parts = vec![(W_QUALITY, quality(reviews))];
        if self.input.taste.is_usable() {
            parts.push((W_FIT, fit));
            parts.push((W_REACH, popularity(reviews)));
        } else {
            parts.push((W_FIT_UNPROVEN, fit));
            parts.push((W_POPULARITY, popularity(reviews)));
        }
        if !self.include.is_empty() {
            let matched = candidate.requested.len() as f64 / self.include.len() as f64;
            parts.push((W_REQUEST, matched));
        }
        if let Some(likeness) = &candidate.likeness {
            parts.push((W_SIMILARITY, likeness.similarity));
        }
        let weight: f64 = parts.iter().map(|(w, _)| w).sum();
        let value: f64 = parts.iter().map(|(w, v)| w * v).sum();
        // A discount on an older copy of the page may be over: it earns
        // nothing, as in the deals tool, which leaves such pages out.
        let stale = self.input.stale.contains_key(&candidate.app.app_id);
        let current = candidate.payable().filter(|_| !stale);
        let deal = current.map_or(0.0, deal_depth) * DEAL_BONUS;
        // A saved rule that could not be checked never excludes, but a
        // candidate that verifiably satisfies every rule is preferred.
        let unverified = if candidate.rules.unverified.is_empty() {
            0.0
        } else {
            UNVERIFIED_PENALTY
        };
        (100.0 * value / weight + deal + wishlist_bonus(candidate.wish) - unverified)
            .clamp(0.0, 100.0)
    }

    /// Applies memory blocks, constraints, request filters and the
    /// recommendation log, in that order.
    fn screen(&self, candidate: &Candidate, caveats: &mut Vec<String>) -> Screening {
        let app = candidate.app;
        let is_owned = candidate.owned.is_some();
        if app.release.coming_soon {
            return Screening::Drop;
        }
        if !is_owned {
            let stale = self.input.stale.contains_key(&app.app_id);
            // Not sold in the user's country, or delisted: nothing to buy.
            if !app.availability.is_available() {
                return Screening::Drop;
            }
            // No price on a page the store just served: nothing to buy
            // either. No price on an older copy is a price we do not
            // know; the game stays, and says so.
            if !app.is_free && app.price.is_none() && !stale {
                return Screening::Drop;
            }
            // A discount that cannot be confirmed is not offered as one.
            if stale && self.input.request.on_sale_only {
                return Screening::Drop;
            }
        }
        if self.dismissed.contains(&app.app_id) {
            return Screening::Drop;
        }
        let exclusion = |reason: String, memory_id| {
            Screening::Exclude(Exclusion {
                app_id: app.app_id,
                name: app.name.clone(),
                reason,
                memory_id,
            })
        };
        if let Some(block) = &candidate.fit.blocked {
            return exclusion(block.reason.clone(), Some(block.memory_id.clone()));
        }
        for caveat in &candidate.rules.caveats {
            if !caveats.contains(caveat) {
                caveats.push(caveat.clone());
            }
        }
        if let Some(violation) = candidate.rules.violations.first() {
            return exclusion(violation.reason.clone(), Some(violation.memory_id.clone()));
        }
        if let Some(reason) = self.request_filter(candidate) {
            return exclusion(reason, None);
        }
        if !self.input.request.allow_repeats && self.recent.contains(&app.app_id) {
            return Screening::Repeat;
        }
        Screening::Keep
    }

    /// Why this request's own filters remove a candidate, if they do.
    fn request_filter(&self, candidate: &Candidate) -> Option<String> {
        let request = self.input.request;
        let unwanted = extract(candidate.app)
            .into_iter()
            .find(|t| self.exclude.iter().any(|matcher| matcher.matches(&t.name)));
        if let Some(found) = unwanted {
            return Some(format!(
                "Has the trait \"{}\", which this request excludes.",
                found.name
            ));
        }
        if candidate.owned.is_some() {
            return None;
        }
        if let (Some(price), Some(ceiling)) = (candidate.payable(), request.max_price_cents)
            && price.final_cents > ceiling
        {
            return Some(format!(
                "Costs {}, above this request's limit of {}.",
                money(price.final_cents, &price.currency),
                money(ceiling, &price.currency)
            ));
        }
        let discounted = candidate.payable().is_some_and(Price::is_discounted);
        (request.on_sale_only && !discounted).then(|| "Not discounted right now.".to_owned())
    }

    /// Turns a selected candidate into the output shape.
    fn explain(&self, candidate: &Candidate) -> Recommendation {
        let mut game = GameCard::from_store(candidate.app);
        game.owned = candidate.owned.map(Ownership::from);
        game.on_wishlist = self.wishlist.contains_key(&candidate.app.app_id);
        game.stale_as_of = self.input.stale.get(&candidate.app.app_id).copied();
        let similar_played = self.input.taste.similar_played(candidate.app, 2);
        let mut reasons = Vec::new();
        self.reasons_for_request(candidate, &mut reasons);
        reasons_from_taste(
            candidate,
            &similar_played,
            self.input.taste.is_usable(),
            &mut reasons,
        );
        reasons.push(self.origin_fact(candidate));
        reasons_from_store(candidate, game.stale_as_of.is_some(), &mut reasons);
        reasons.truncate(MAX_REASONS);
        let mut cautions = cautions(candidate, self.input.taste.is_usable());
        if candidate.owned.is_none()
            && let Some(as_of) = game.stale_as_of
        {
            let age = text::age(self.input.now.saturating_sub(as_of));
            cautions.push(if candidate.app.price.is_none() && !candidate.app.is_free {
                format!(
                    "Price unknown: Steam could not be reached and the store data is from {age} ago."
                )
            } else {
                format!(
                    "Steam could not be reached: the price is from {age} ago and may have changed."
                )
            });
        }

        Recommendation {
            game,
            score: text::score(candidate.score),
            source: if self.origins.similar {
                RecommendationSource::Similar
            } else {
                candidate.origin
            },
            reasons,
            cautions,
            similar_played,
            memory_ids: applied_memories(&candidate.fit, &candidate.rules),
        }
    }

    /// Reasons that answer what this request asked for.
    fn reasons_for_request(&self, candidate: &Candidate, reasons: &mut Vec<String>) {
        if let Some(likeness) = candidate.likeness.as_ref().filter(|l| !l.shared.is_empty()) {
            reasons.push(format!(
                "Similar to {}: shares {}.",
                likeness.name,
                text::list(&likeness.shared)
            ));
        }
        if !candidate.requested.is_empty() {
            reasons.push(format!(
                "Has the requested traits: {}.",
                text::list(&candidate.requested)
            ));
        }
    }

    /// The fact that put the candidate into the pool.
    fn origin_fact(&self, candidate: &Candidate) -> String {
        if let Some(game) = candidate.owned {
            return if game.playtime_minutes == 0 {
                "You own it and have never launched it.".to_owned()
            } else {
                format!(
                    "You own it and have played it for only {}.",
                    text::hours(hours(game.playtime_minutes))
                )
            };
        }
        if let Some(wish) = candidate.wish {
            let since = wish
                .added_at
                .filter(|at| *at <= self.input.now)
                .map(|at| format!(" for {}", text::span(self.input.now - at)));
            return format!("On your wishlist{}.", since.unwrap_or_default());
        }
        match self.input.featured.list_of(candidate.app.app_id) {
            Some(list) => format!("On Steam's {} list right now.", list_name(list)),
            None => "Featured on the Steam store right now.".to_owned(),
        }
    }
}

/// Ids of the memories that shaped how a candidate is presented: those
/// behind its fit, and saved rules that could not be checked for it.
pub(crate) fn applied_memories(fit: &FitScore, rules: &Evaluation) -> Vec<MemoryId> {
    let mut ids = fit.memory_ids.clone();
    ids.extend(rules.unverified.iter().map(|open| open.memory_id.clone()));
    ids.sort();
    ids.dedup();
    ids
}

/// Discount depth in 0.0..=1.0.
pub(crate) fn deal_depth(price: &Price) -> f64 {
    if !price.is_discounted() {
        return 0.0;
    }
    (f64::from(price.discount_percent) / FULL_DEAL_PERCENT).min(1.0)
}

/// Bonus points for being on the wishlist, larger for higher ranks.
fn wishlist_bonus(wish: Option<&WishlistItem>) -> f64 {
    wish.map_or(0.0, |item| {
        let ranked = if item.priority == 0 {
            0.0
        } else {
            WISHLIST_PRIORITY_BONUS / f64::from(item.priority).sqrt()
        };
        WISHLIST_BONUS + ranked
    })
}

/// Total order of candidates: score, then name, then app id.
fn rank_order(a: &Candidate, b: &Candidate) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.app.name.to_lowercase().cmp(&b.app.name.to_lowercase()))
        .then_with(|| a.app.app_id.cmp(&b.app.app_id))
}

/// Picks up to `limit` candidates by maximal marginal relevance, then
/// makes sure every requested source is represented. The result is in
/// pick order: best first, each further pick the best that is unlike the
/// ones before it. A source's representative takes the place of the pick
/// it replaced. A "similar to" request is the exception: what was asked
/// for is likeness, so its picks are listed most alike first.
fn select(mut eligible: Vec<Candidate<'_>>, limit: usize, origins: Origins) -> Vec<Candidate<'_>> {
    eligible.sort_by(rank_order);
    let mut selected: Vec<Candidate> = Vec::new();
    while selected.len() < limit && !eligible.is_empty() {
        let mut best = (0, f64::NEG_INFINITY);
        for (index, candidate) in eligible.iter().enumerate() {
            let relevance = marginal_relevance(candidate, &selected);
            if relevance > best.1 {
                best = (index, relevance);
            }
        }
        selected.push(eligible.remove(best.0));
    }
    if origins.similar {
        selected.sort_by(rank_order);
    } else {
        represent_sources(&mut selected, &mut eligible);
    }
    selected
}

/// A candidate's score minus the penalty for resembling a game that is
/// already on the list.
fn marginal_relevance(candidate: &Candidate, selected: &[Candidate]) -> f64 {
    let closest = selected
        .iter()
        .map(|picked| candidate.vector.similarity(&picked.vector))
        .fold(0.0, f64::max);
    candidate.score - DIVERSITY_PENALTY * closest
}

/// Gives each source that is missing from a full list its best remaining
/// candidate, if that candidate is reasonable. It replaces the last pick
/// of a source that has more than one, so no source loses its only slot.
/// `selected` must be in pick order and `remaining` sorted by rank.
fn represent_sources<'a>(selected: &mut [Candidate<'a>], remaining: &mut Vec<Candidate<'a>>) {
    for source in POOL_SOURCES {
        if selected.iter().any(|c| c.origin == source) {
            continue;
        }
        let Some(index) = remaining.iter().position(|c| c.origin == source) else {
            continue;
        };
        let weakest = selected
            .iter()
            .map(|c| c.score)
            .fold(f64::INFINITY, f64::min);
        let floor = REPRESENTATIVE_MIN_SCORE.max(weakest - REPRESENTATIVE_SLACK);
        if remaining[index].score < floor {
            continue;
        }
        let crowded = |c: &Candidate| selected.iter().filter(|s| s.origin == c.origin).count() > 1;
        if let Some(slot) = selected.iter().rposition(crowded) {
            selected[slot] = remaining.remove(index);
        }
    }
}

/// Reasons drawn from the user's taste: memories, shared traits and the
/// closest played game.
fn reasons_from_taste(
    candidate: &Candidate,
    similar_played: &[crate::output::SimilarPlayed],
    usable: bool,
    reasons: &mut Vec<String>,
) {
    let fit = &candidate.fit;
    let mut remembered: Vec<&str> = Vec::new();
    for effect in &fit.memory_effects {
        let verb = match effect.sentiment {
            Sentiment::Love => "love",
            Sentiment::Like => "like",
            Sentiment::Dislike | Sentiment::Avoid => continue,
        };
        remembered.push(&effect.trait_name);
        reasons.push(format!(
            "You told us you {verb} {} (saved preference).",
            effect.trait_name
        ));
    }
    let observed: Vec<&str> = fit
        .liked_traits
        .iter()
        .map(String::as_str)
        .filter(|name| !remembered.contains(name))
        .take(NAMED_TRAITS)
        .collect();
    if usable && !observed.is_empty() {
        reasons.push(format!(
            "Shares traits with games you play: {}.",
            text::list(&observed)
        ));
    }
    if let Some(closest) = similar_played.first() {
        let played = if closest.playtime_hours > 0.0 {
            format!(
                "which you played for {}",
                text::hours(closest.playtime_hours)
            )
        } else {
            "which you rated highly".to_owned()
        };
        reasons.push(format!(
            "Closest game in your library: {}, {played}.",
            closest.name
        ));
    }
}

/// Reasons drawn from the store page: reviews and the current offer.
/// `stale` is set for an older copy of the store page: its discount is not
/// given as a reason, since it may be over.
fn reasons_from_store(candidate: &Candidate, stale: bool, reasons: &mut Vec<String>) {
    let app = candidate.app;
    if let Some((ratio, reviews)) = review_share(app.reviews.as_ref())
        && ratio >= GOOD_REVIEW_RATIO
        && reviews.total() >= MIN_REVIEWS_FOR_REASON
    {
        reasons.push(format!(
            "{}% of {} user reviews are positive.",
            percent(ratio),
            count(reviews.total())
        ));
    }
    if candidate.owned.is_some() {
        return;
    }
    if app.is_free {
        reasons.push("Free to play.".to_owned());
    } else if let Some(price) = candidate.payable().filter(|p| p.is_discounted() && !stale) {
        reasons.push(discount_sentence(price));
    }
}

/// "40% off: 11.99 USD instead of 19.99 USD."
pub(crate) fn discount_sentence(price: &Price) -> String {
    format!(
        "{}% off: {} instead of {}.",
        price.discount_percent,
        money(price.final_cents, &price.currency),
        money(price.initial_cents, &price.currency)
    )
}

/// The positive share of a review summary that has reviews.
pub(crate) fn review_share(reviews: Option<&ReviewSummary>) -> Option<(f64, &ReviewSummary)> {
    let reviews = reviews?;
    Some((reviews.positive_ratio()?, reviews))
}

/// "Recent reviews are 55% positive (of 300), below the overall 85%."
/// when recent reviews are clearly worse than the overall share.
pub(crate) fn recent_decline(app: &StoreApp) -> Option<String> {
    let (overall, _) = review_share(app.reviews.as_ref())?;
    let (recent, reviews) = review_share(app.recent_reviews.as_ref())?;
    let clearly_worse = reviews.total() >= MIN_RECENT_REVIEWS && recent <= overall - RECENT_DROP;
    clearly_worse.then(|| {
        format!(
            "Recent reviews are {}% positive (of {}), below the overall {}%.",
            percent(recent),
            count(reviews.total()),
            percent(overall)
        )
    })
}

/// Facts that speak against a candidate.
fn cautions(candidate: &Candidate, usable: bool) -> Vec<String> {
    let (app, fit) = (candidate.app, &candidate.fit);
    let mut cautions = Vec::new();
    if !fit.disliked_traits.is_empty() {
        let named: Vec<&String> = fit.disliked_traits.iter().take(NAMED_TRAITS).collect();
        cautions.push(format!(
            "Has traits you dislike or avoided before: {}.",
            text::list(&named)
        ));
    }
    match review_share(app.reviews.as_ref()) {
        None => cautions.push("No user reviews yet.".to_owned()),
        Some((ratio, reviews)) if ratio < MIXED_REVIEW_RATIO => cautions.push(format!(
            "Only {}% of {} user reviews are positive.",
            percent(ratio),
            count(reviews.total())
        )),
        Some((_, reviews)) if reviews.total() < MIN_REVIEWS_FOR_REASON => cautions.push(format!(
            "Only {} user reviews so far, so the rating is uncertain.",
            count(reviews.total())
        )),
        Some(_) => {}
    }
    cautions.extend(recent_decline(app));
    if app.release.early_access {
        cautions.push("In Early Access.".to_owned());
    }
    if !fit.known {
        cautions.push("No tags or genres are available, so the taste fit is unknown.".to_owned());
    } else if usable && fit.thin {
        cautions.push(
            "Described only by a few or very common tags, so the taste fit is a guess.".to_owned(),
        );
    } else if usable && fit.score < 45 && fit.liked_traits.is_empty() {
        cautions.push("Shares few traits with the games you play.".to_owned());
    }
    cautions.truncate(MAX_CAUTIONS);
    // Never cut off: a saved rule that could not be checked for this pick.
    cautions.extend(
        candidate
            .rules
            .unverified
            .iter()
            .map(|open| open.reason.clone()),
    );
    cautions
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::memory::{GameVerdict, MemoryId, MemorySource, PlatformRequirement, Rule};
    use crate::model::Release;
    use crate::testing::{owned, price, store_app};

    const NOW: UnixSeconds = 1_800_000_000;
    const SOULS: &[&str] = &["Souls-like", "Dark Fantasy", "Action RPG", "Difficult"];
    const FARM: &[&str] = &["Farming Sim", "Life Sim", "Relaxing", "Pixel Graphics"];
    const PUZZLE: &[&str] = &["Puzzle", "Logic", "Minimalist", "Short"];

    /// A scripted world: what the user owns, wants and sees in the store.
    #[derive(Default)]
    struct World {
        owned: Vec<OwnedGame>,
        wishlist: Vec<WishlistItem>,
        featured: FeaturedLists,
        apps: Vec<StoreApp>,
        memories: Vec<Memory>,
        log: Vec<RecommendationLogEntry>,
        /// Pages that are older copies: when each was fetched.
        stale: StalePages,
    }

    impl World {
        /// A player with four Souls-likes at 75 recent hours each.
        fn souls_fan() -> World {
            let mut world = World::default();
            for id in 1..=4 {
                let name = format!("Souls {id}");
                world.owned.push(OwnedGame {
                    last_played: Some(NOW - 30 * DAY),
                    ..owned(id, &name, 75 * 60)
                });
                world.apps.push(store_app(id, &name, SOULS));
            }
            world
        }

        fn backlog(mut self, app: StoreApp) -> Self {
            self.owned.push(owned(app.app_id.0, &app.name, 0));
            self.apps.push(app);
            self
        }

        fn wish(mut self, app: StoreApp) -> Self {
            self.wishlist.push(WishlistItem {
                app_id: app.app_id,
                priority: self.wishlist.len() as u32 + 1,
                added_at: Some(NOW - 400 * DAY),
            });
            self.apps.push(app);
            self
        }

        fn store(mut self, app: StoreApp) -> Self {
            self.featured.top_sellers.push(app.app_id);
            self.apps.push(app);
            self
        }

        fn remember(mut self, id: &str, rule: Rule) -> Self {
            self.memories.push(Memory {
                id: MemoryId(id.to_owned()),
                text: "user statement".to_owned(),
                rule: Some(rule),
                source: MemorySource::Conversation,
                created_at: NOW - 10,
                updated_at: NOW - 10,
                expires_at: None,
            });
            self
        }

        fn run(&self, request: &RecommendRequest) -> RecommendationSet {
            let taste = TasteModel::build(&self.owned, &self.apps, &self.memories, NOW);
            recommend(&RecommendInput {
                owned: &self.owned,
                wishlist: &self.wishlist,
                featured: &self.featured,
                apps: &self.apps,
                taste: &taste,
                memories: &self.memories,
                log: &self.log,
                request,
                now: NOW,
                coverage: taste.coverage(true),
                stale: &self.stale,
            })
        }

        fn default_run(&self) -> RecommendationSet {
            self.run(&RecommendRequest::default())
        }
    }

    fn names(set: &RecommendationSet) -> Vec<&str> {
        set.items.iter().map(|r| r.game.name.as_str()).collect()
    }

    fn reviewed(mut app: StoreApp, positive: u32, negative: u32) -> StoreApp {
        app.reviews = Some(ReviewSummary {
            positive,
            negative,
            label: None,
        });
        app
    }

    fn avoid(subject: &str) -> Rule {
        Rule::Taste {
            subject: subject.to_owned(),
            sentiment: Sentiment::Avoid,
        }
    }

    #[test]
    fn taste_outranks_a_higher_rating() {
        let world = World::souls_fan()
            .backlog(store_app(10, "Unplayed Souls", SOULS))
            .backlog(reviewed(store_app(11, "Cosy Farm", FARM), 9_800, 200));
        let set = world.default_run();
        assert_eq!(names(&set), ["Unplayed Souls", "Cosy Farm"]);
        assert!(set.items[0].score > set.items[1].score + 10);
        assert_eq!(set.items[0].source, RecommendationSource::Backlog);
    }

    #[test]
    fn default_sources_are_backlog_wishlist_and_store() {
        let world = World::souls_fan()
            .backlog(store_app(10, "Backlog Game", SOULS))
            .wish(store_app(11, "Wished Game", SOULS))
            .store(store_app(12, "Store Game", SOULS));
        let set = world.default_run();
        let mut sources: Vec<RecommendationSource> = set.items.iter().map(|r| r.source).collect();
        sources.sort_by_key(|s| *s as u8);
        assert_eq!(
            sources,
            [
                RecommendationSource::Backlog,
                RecommendationSource::Wishlist,
                RecommendationSource::Store
            ]
        );
        // Played favourites are not candidates.
        assert!(!names(&set).iter().any(|n| n.starts_with("Souls ")));
    }

    #[test]
    fn requested_sources_restrict_the_pool() {
        let world = World::souls_fan()
            .backlog(store_app(10, "Backlog Game", SOULS))
            .wish(store_app(11, "Wished Game", SOULS))
            .store(store_app(12, "Store Game", SOULS));
        let request = RecommendRequest {
            sources: vec![RecommendationSource::Wishlist],
            ..RecommendRequest::default()
        };
        assert_eq!(names(&world.run(&request)), ["Wished Game"]);
    }

    #[test]
    fn backlog_skips_games_being_played_and_games_already_played() {
        let mut world = World::souls_fan();
        let current = OwnedGame {
            playtime_2weeks_minutes: 50,
            ..owned(10, "Just Started", 50)
        };
        let yesterday = OwnedGame {
            last_played: Some(NOW - DAY),
            ..owned(11, "Tried Yesterday", 20)
        };
        let old = OwnedGame {
            last_played: Some(NOW - 90 * DAY),
            ..owned(12, "Tried Long Ago", 100)
        };
        for game in [current, yesterday, old] {
            world.apps.push(store_app(game.app_id.0, &game.name, SOULS));
            world.owned.push(game);
        }
        let set = world.default_run();
        assert_eq!(names(&set), ["Tried Long Ago"]);
        assert_eq!(
            set.items[0]
                .reasons
                .iter()
                .filter(|r| r.contains("only 1.7 hours"))
                .count(),
            1
        );
    }

    #[test]
    fn only_released_buyable_games_appear() {
        let mut dlc = store_app(10, "Expansion", SOULS);
        dlc.kind = AppKind::Dlc;
        let mut unreleased = store_app(11, "Next Year", SOULS);
        unreleased.release = Release {
            date: None,
            coming_soon: true,
            early_access: false,
        };
        let mut unavailable = store_app(12, "Region Locked", SOULS);
        unavailable.price = None;
        let mut free = store_app(13, "Free Game", SOULS);
        free.is_free = true;
        free.price = None;
        let world = World::souls_fan()
            .wish(dlc)
            .wish(unreleased)
            .store(unavailable)
            .store(free);
        let set = world.default_run();
        assert_eq!(names(&set), ["Free Game"]);
        assert!(set.excluded.is_empty(), "silent drops are not exclusions");
        assert!(set.items[0].reasons.contains(&"Free to play.".to_owned()));
    }

    #[test]
    fn an_avoid_memory_removes_the_top_pick_and_reports_it() {
        let horror = &["Souls-like", "Horror", "Dark Fantasy", "Action RPG"];
        let world = World::souls_fan()
            .store(store_app(10, "Dread Souls", horror))
            .store(store_app(11, "Cosy Farm", FARM));
        assert_eq!(world.default_run().items[0].game.name, "Dread Souls");

        let world = world.remember("mem_horror", avoid("horror"));
        let set = world.default_run();
        assert_eq!(names(&set), ["Cosy Farm"]);
        assert_eq!(set.excluded.len(), 1);
        assert_eq!(set.excluded[0].name, "Dread Souls");
        assert_eq!(
            set.excluded[0].memory_id,
            Some(MemoryId("mem_horror".into()))
        );
        assert!(set.excluded[0].reason.contains("Horror"));
    }

    #[test]
    fn not_interested_blocks_one_app_only() {
        let world = World::souls_fan()
            .store(store_app(10, "Souls A", SOULS))
            .store(store_app(11, "Souls B", SOULS))
            .remember(
                "mem_no",
                Rule::GameFeedback {
                    app_id: AppId(10),
                    name: "Souls A".into(),
                    verdict: GameVerdict::NotInterested,
                },
            );
        let set = world.default_run();
        assert_eq!(names(&set), ["Souls B"]);
        assert_eq!(set.excluded[0].memory_id, Some(MemoryId("mem_no".into())));
    }

    #[test]
    fn constraints_exclude_with_the_memory_id() {
        let mut pricey = store_app(10, "Pricey Souls", SOULS);
        pricey.price = Some(price("USD", 5999, 0));
        let world = World::souls_fan()
            .store(pricey)
            .store(store_app(11, "Cheap Souls", SOULS))
            .backlog(store_app(12, "Owned Souls", SOULS))
            .remember(
                "mem_budget",
                Rule::Budget {
                    max_price_cents: 3000,
                    currency: "USD".into(),
                },
            );
        let set = world.default_run();
        assert_eq!(set.items.len(), 2);
        assert_eq!(set.excluded.len(), 1);
        assert_eq!(set.excluded[0].name, "Pricey Souls");
        assert_eq!(
            set.excluded[0].memory_id,
            Some(MemoryId("mem_budget".into()))
        );
        assert!(set.excluded[0].reason.contains("59.99 USD"));
    }

    #[test]
    fn platform_rules_apply_to_owned_games_too() {
        let mut verified = store_app(10, "Deck Souls", SOULS);
        verified.deck = Some(crate::model::DeckCompat::Verified);
        let world = World::souls_fan()
            .backlog(verified)
            .backlog({
                let mut app = store_app(11, "Handheld Hostile", SOULS);
                app.deck = Some(crate::model::DeckCompat::Unsupported);
                app
            })
            .remember(
                "mem_deck",
                Rule::Platform {
                    require: PlatformRequirement::DeckVerified,
                },
            );
        let set = world.default_run();
        assert_eq!(names(&set), ["Deck Souls"]);
        assert_eq!(set.excluded[0].name, "Handheld Hostile");
        assert!(set.excluded[0].reason.starts_with("Rated Unsupported"));
        assert_eq!(set.excluded[0].memory_id, Some(MemoryId("mem_deck".into())));
    }

    #[test]
    fn a_rule_that_cannot_be_checked_never_excludes_but_ranks_lower() {
        // Two equal matches; Valve has rated only one for the Deck.
        let mut verified = store_app(10, "Deck Souls", SOULS);
        verified.deck = Some(crate::model::DeckCompat::Verified);
        let mut unreviewed = store_app(12, "Fresh Souls", SOULS);
        unreviewed.reviews = None;
        unreviewed.deck = Some(crate::model::DeckCompat::Verified);
        let world = World::souls_fan()
            .backlog(store_app(11, "Aaa Unrated Souls", SOULS))
            .backlog(verified)
            .store(unreviewed)
            .remember(
                "mem_deck",
                Rule::Platform {
                    require: PlatformRequirement::DeckVerified,
                },
            )
            .remember("mem_reviews", Rule::MinReviewScore { percent: 80 });
        let set = world.default_run();
        assert!(set.excluded.is_empty(), "{:?}", set.excluded);
        assert_eq!(set.items.len(), 3);
        assert_eq!(set.items[0].game.name, "Deck Souls", "verified leads");
        assert!(set.items[0].memory_ids.is_empty());
        let unrated = set
            .items
            .iter()
            .find(|r| r.game.name == "Aaa Unrated Souls")
            .unwrap();
        assert!(unrated.score < set.items[0].score);
        assert_eq!(
            unrated.cautions.last().map(String::as_str),
            Some(
                "Steam Deck compatibility is not rated, so your requirement of Verified could not be checked."
            )
        );
        assert_eq!(unrated.memory_ids, [MemoryId("mem_deck".into())]);
        let fresh = set
            .items
            .iter()
            .find(|r| r.game.name == "Fresh Souls")
            .unwrap();
        assert!(fresh.cautions.iter().any(|c| c.contains("no user reviews")));
        assert_eq!(fresh.memory_ids, [MemoryId("mem_reviews".into())]);
    }

    #[test]
    fn a_foreign_currency_budget_becomes_a_caveat() {
        let world = World::souls_fan()
            .store(store_app(10, "Souls A", SOULS))
            .store(store_app(11, "Souls B", SOULS))
            .remember(
                "mem_budget",
                Rule::Budget {
                    max_price_cents: 100,
                    currency: "EUR".into(),
                },
            );
        let set = world.default_run();
        assert_eq!(set.items.len(), 2);
        let about_budget: Vec<&String> = set.caveats.iter().filter(|c| c.contains("EUR")).collect();
        assert_eq!(about_budget.len(), 1, "reported once, not per game");
    }

    #[test]
    fn request_filters_apply() {
        let mut sale = store_app(10, "On Sale", SOULS);
        sale.price = Some(price("USD", 3999, 50));
        let mut pricey = store_app(11, "Full Price", SOULS);
        pricey.price = Some(price("USD", 5999, 0));
        let world = World::souls_fan()
            .store(sale)
            .store(pricey)
            .store(store_app(12, "Farm Life", FARM))
            .backlog(store_app(13, "Owned Souls", SOULS));

        let capped = world.run(&RecommendRequest {
            max_price_cents: Some(2500),
            ..RecommendRequest::default()
        });
        assert!(!names(&capped).contains(&"Full Price"));
        assert!(names(&capped).contains(&"On Sale"));
        let cap_reason = &capped
            .excluded
            .iter()
            .find(|e| e.name == "Full Price")
            .unwrap()
            .reason;
        assert_eq!(
            cap_reason,
            "Costs 59.99 USD, above this request's limit of 25.00 USD."
        );

        let on_sale = world.run(&RecommendRequest {
            on_sale_only: true,
            ..RecommendRequest::default()
        });
        assert_eq!(
            names(&on_sale),
            ["On Sale", "Owned Souls"],
            "owned games are exempt"
        );

        let no_farming = world.run(&RecommendRequest {
            exclude_traits: vec!["farming sim".into()],
            ..RecommendRequest::default()
        });
        assert!(!names(&no_farming).contains(&"Farm Life"));
        assert!(no_farming.excluded.iter().all(|e| e.memory_id.is_none()));
    }

    #[test]
    fn included_traits_lift_matching_games() {
        let world = World::souls_fan()
            .store(store_app(10, "Souls Again", SOULS))
            .store(store_app(11, "Brain Teaser", PUZZLE));
        assert_eq!(world.default_run().items[0].game.name, "Souls Again");
        let set = world.run(&RecommendRequest {
            include_traits: vec!["puzzles".into()],
            ..RecommendRequest::default()
        });
        assert_eq!(set.items[0].game.name, "Brain Teaser");
        assert_eq!(set.items[0].reasons[0], "Has the requested traits: Puzzle.");
    }

    #[test]
    fn small_review_samples_rank_below_large_ones() {
        let world = World::souls_fan()
            .store(reviewed(store_app(10, "Tiny Sample", SOULS), 38, 2))
            .store(reviewed(store_app(11, "Big Sample", SOULS), 73_600, 6_400));
        let set = world.default_run();
        assert_eq!(names(&set), ["Big Sample", "Tiny Sample"]);
        assert!(
            set.items[1]
                .cautions
                .iter()
                .any(|c| c.contains("Only 40 user reviews"))
        );
    }

    #[test]
    fn a_deeper_discount_breaks_a_tie() {
        let mut cheap = store_app(10, "Zeta Deal", SOULS);
        cheap.price = Some(price("USD", 1999, 60));
        let world = World::souls_fan()
            .store(store_app(11, "Alpha Full", SOULS))
            .store(cheap);
        let set = world.default_run();
        assert_eq!(names(&set), ["Zeta Deal", "Alpha Full"]);
        assert!(
            set.items[0]
                .reasons
                .contains(&"60% off: 7.99 USD instead of 19.99 USD.".to_owned())
        );
    }

    #[test]
    fn wishlist_rank_is_a_small_prior() {
        let world = World::souls_fan()
            .wish(store_app(10, "First Wish", SOULS))
            .wish(store_app(11, "Second Wish", SOULS))
            .store(store_app(12, "Aardvark Souls", SOULS));
        let set = world.default_run();
        assert_eq!(names(&set), ["First Wish", "Second Wish", "Aardvark Souls"]);
        assert!(set.items[0].score - set.items[2].score <= 8);
        assert!(
            set.items[0]
                .reasons
                .contains(&"On your wishlist for 13 months.".to_owned())
        );
        assert!(set.items[0].game.on_wishlist);
    }

    #[test]
    fn shown_games_are_not_repeated_for_three_weeks() {
        let mut world = World::souls_fan()
            .store(store_app(10, "Souls A", SOULS))
            .store(store_app(11, "Souls B", SOULS));
        let entry = |app: u32, days: i64, outcome| RecommendationLogEntry {
            app_id: AppId(app),
            at: NOW - days * DAY,
            outcome,
        };
        world.log = vec![entry(10, 5, RecommendationOutcome::Shown)];
        let set = world.default_run();
        assert_eq!(names(&set), ["Souls B"]);
        assert!(
            set.caveats
                .iter()
                .any(|c| c.starts_with("1 game was left out"))
        );

        let repeats = world.run(&RecommendRequest {
            allow_repeats: true,
            ..RecommendRequest::default()
        });
        assert_eq!(repeats.items.len(), 2);

        world.log = vec![entry(10, 22, RecommendationOutcome::Shown)];
        assert_eq!(world.default_run().items.len(), 2, "the window has passed");
    }

    #[test]
    fn dismissed_games_stay_away_for_half_a_year() {
        let mut world = World::souls_fan()
            .store(store_app(10, "Souls A", SOULS))
            .store(store_app(11, "Souls B", SOULS));
        let dismissed = |days: i64| RecommendationLogEntry {
            app_id: AppId(10),
            at: NOW - days * DAY,
            outcome: RecommendationOutcome::Dismissed,
        };
        world.log = vec![dismissed(100)];
        let request = RecommendRequest {
            allow_repeats: true,
            ..RecommendRequest::default()
        };
        assert_eq!(
            names(&world.run(&request)),
            ["Souls B"],
            "even with allow_repeats"
        );
        world.log = vec![dismissed(181)];
        assert_eq!(world.run(&request).items.len(), 2);
    }

    #[test]
    fn near_identical_games_do_not_fill_the_list() {
        let mut world = World::souls_fan();
        for id in 10..18 {
            world = world.store(store_app(id, &format!("Souls Clone {id}"), SOULS));
        }
        let world = world
            .store(store_app(20, "Brain Teaser", PUZZLE))
            .store(store_app(21, "Cosy Farm", FARM));
        let set = world.run(&RecommendRequest {
            limit: 4,
            ..RecommendRequest::default()
        });
        let clones = names(&set)
            .iter()
            .filter(|n| n.starts_with("Souls Clone"))
            .count();
        assert_eq!(set.items.len(), 4);
        assert!(clones <= 3, "{:?}", names(&set));
        assert_eq!(
            set.items[0].game.name, "Souls Clone 10",
            "the best match still leads"
        );
        // The list is presented in the order it was picked: after the
        // best match comes the best game that is unlike it, not the
        // next clone, although every clone scores higher.
        assert!(
            !set.items[1].game.name.starts_with("Souls Clone"),
            "{:?}",
            names(&set)
        );
        assert!(set.items[1].score < set.items[3].score.max(set.items[2].score));
    }

    #[test]
    fn every_requested_source_gets_a_slot_when_reasonable() {
        let mut world = World::souls_fan();
        for id in 10..16 {
            world = world.store(store_app(id, &format!("Store Souls {id}"), SOULS));
        }
        // Slightly weaker than every store game, and a twin of them all,
        // so relevance alone would never pick it.
        let world = world.backlog(reviewed(store_app(30, "Owned Souls", SOULS), 850, 150));
        let set = world.run(&RecommendRequest {
            limit: 3,
            ..RecommendRequest::default()
        });
        assert_eq!(set.items.len(), 3);
        assert_eq!(set.items[2].game.name, "Owned Souls", "{:?}", names(&set));
        assert_eq!(set.items[2].source, RecommendationSource::Backlog);
    }

    #[test]
    fn a_weak_candidate_does_not_get_a_guaranteed_slot() {
        let mut world = World::souls_fan();
        for id in 10..16 {
            world = world.store(store_app(id, &format!("Store Souls {id}"), SOULS));
        }
        let world = world.backlog(reviewed(store_app(30, "Shovelware", FARM), 20, 80));
        let set = world.run(&RecommendRequest {
            limit: 3,
            ..RecommendRequest::default()
        });
        assert!(!names(&set).contains(&"Shovelware"));
    }

    #[test]
    fn similar_ranks_the_pool_by_likeness_and_says_where_it_looked() {
        let anchor = store_app(99, "Loop Hero", &["Roguelike", "Deckbuilder", "Strategy"]);
        let mut world = World::souls_fan()
            .store(store_app(10, "Souls Again", SOULS))
            .store(store_app(
                11,
                "Card Run",
                &["Roguelike", "Deckbuilder", "Card Game"],
            ))
            .backlog(store_app(
                12,
                "Spire",
                &["Deckbuilder", "Roguelike", "Turn-Based"],
            ));
        world.apps.push(anchor);
        let request = RecommendRequest {
            similar_to: vec![AppId(99), AppId(12_345)],
            ..RecommendRequest::default()
        };
        let set = world.run(&request);
        assert_eq!(set.items.len(), 3);
        assert!(
            !names(&set).contains(&"Loop Hero"),
            "the anchor is not a result"
        );
        assert!(names(&set)[..2].contains(&"Card Run") && names(&set)[..2].contains(&"Spire"));
        assert!(
            set.items
                .iter()
                .all(|r| r.source == RecommendationSource::Similar)
        );
        assert!(set.items[0].reasons[0].starts_with("Similar to Loop Hero: shares "));
        assert!(set.caveats.iter().any(|c| c.contains("no similarity API")));
        assert!(set.caveats.iter().any(|c| c.contains("app 12345")));
    }

    #[test]
    fn the_similar_source_alone_is_ignored_with_a_caveat() {
        let world = World::souls_fan().store(store_app(10, "Souls Again", SOULS));
        let set = world.run(&RecommendRequest {
            sources: vec![RecommendationSource::Similar],
            ..RecommendRequest::default()
        });
        assert_eq!(set.items.len(), 1);
        assert!(set.caveats.iter().any(|c| c.contains("similar_to")));
    }

    #[test]
    fn without_a_usable_model_quality_and_popularity_decide() {
        let world = World::default()
            .store(reviewed(store_app(10, "Niche Gem", SOULS), 95, 5))
            .store(reviewed(
                store_app(11, "Blockbuster", FARM),
                190_000,
                10_000,
            ))
            .store(reviewed(store_app(12, "Flop", PUZZLE), 3_000, 7_000));
        let set = world.default_run();
        assert_eq!(names(&set), ["Blockbuster", "Niche Gem", "Flop"]);
        assert!(
            set.caveats
                .iter()
                .any(|c| c.contains("too small to infer taste"))
        );
        assert!(
            set.items[0]
                .reasons
                .iter()
                .all(|r| !r.contains("games you play"))
        );
        assert!(set.items[2].cautions[0].starts_with("Only 30% of 10,000"));
    }

    #[test]
    fn memories_still_steer_without_a_library() {
        let world = World::default()
            .store(store_app(10, "Souls Game", SOULS))
            .store(store_app(11, "Farm Game", FARM))
            .remember(
                "mem_love",
                Rule::Taste {
                    subject: "farming sims".into(),
                    sentiment: Sentiment::Love,
                },
            );
        let set = world.default_run();
        assert_eq!(set.items[0].game.name, "Farm Game");
        assert_eq!(set.items[0].memory_ids, [MemoryId("mem_love".into())]);
        assert_eq!(
            set.items[0].reasons[0],
            "You told us you love Farming Sim (saved preference)."
        );
    }

    #[test]
    fn explanations_state_facts() {
        let mut candidate = store_app(10, "Unplayed Souls", SOULS);
        candidate.release.early_access = true;
        candidate.recent_reviews = Some(ReviewSummary {
            positive: 100,
            negative: 100,
            label: None,
        });
        let world = World::souls_fan().backlog(candidate);
        let item = &world.default_run().items[0];
        assert_eq!(
            item.reasons,
            [
                "Shares traits with games you play: Souls-like, Dark Fantasy, Action RPG.",
                "Closest game in your library: Souls 1, which you played for 75 hours.",
                "You own it and have never launched it.",
                "90% of 10,000 user reviews are positive.",
            ]
        );
        assert_eq!(
            item.cautions,
            [
                "Recent reviews are 50% positive (of 200), below the overall 90%.",
                "In Early Access.",
            ]
        );
        assert_eq!(item.similar_played[0].name, "Souls 1");
        assert!(item.game.owned.is_some());
    }

    #[test]
    fn notes_are_passed_through() {
        let mut world = World::souls_fan().store(store_app(10, "Souls Again", SOULS));
        world.memories.push(Memory {
            id: MemoryId("note".into()),
            text: "I mostly play on weekends with my brother".into(),
            rule: None,
            source: MemorySource::Conversation,
            created_at: NOW,
            updated_at: NOW,
            expires_at: None,
        });
        let set = world.default_run();
        assert_eq!(set.notes.len(), 1);
        assert_eq!(set.notes[0].id, MemoryId("note".into()));
    }

    #[test]
    fn exclusions_are_capped_and_memory_driven_ones_come_first() {
        let mut world = World::souls_fan().remember("mem_horror", avoid("horror"));
        for id in 10..20 {
            let mut app = store_app(id, &format!("Pricey {id}"), SOULS);
            app.price = Some(price("USD", 9999, 0));
            world = world.store(app);
        }
        let world = world
            .store(store_app(30, "Horror Souls", &["Souls-like", "Horror"]))
            .store(store_app(31, "Cheap Souls", SOULS));
        let set = world.run(&RecommendRequest {
            max_price_cents: Some(5000),
            ..RecommendRequest::default()
        });
        assert_eq!(set.excluded.len(), MAX_EXCLUSIONS);
        assert_eq!(set.excluded[0].name, "Horror Souls");
    }

    #[test]
    fn limits_are_clamped() {
        let mut world = World::souls_fan();
        for id in 10..50 {
            world = world.store(store_app(
                id,
                &format!("Game {id}"),
                &[&format!("Tag {id}")],
            ));
        }
        let zero = world.run(&RecommendRequest {
            limit: 0,
            ..RecommendRequest::default()
        });
        assert_eq!(zero.items.len(), 1);
        let huge = world.run(&RecommendRequest {
            limit: 10_000,
            ..RecommendRequest::default()
        });
        assert_eq!(huge.items.len(), MAX_RECOMMENDATIONS);
    }

    #[test]
    fn an_empty_world_yields_an_empty_answer() {
        let set = World::default().default_run();
        assert!(set.items.is_empty() && set.excluded.is_empty());
        assert!(
            set.caveats
                .contains(&"No candidate passed the filters.".to_owned())
        );
    }

    #[test]
    fn results_are_deterministic() {
        let mut world = World::souls_fan();
        for id in 10..30 {
            world = world.store(store_app(id, &format!("Game {}", id % 7), SOULS));
        }
        let first = world.default_run();
        world.apps.reverse();
        world.owned.reverse();
        world.featured.top_sellers.reverse();
        assert_eq!(first, world.default_run());
    }

    fn plan<'a>(
        owned: &'a [OwnedGame],
        wishlist: &'a [WishlistItem],
        featured: &'a FeaturedLists,
        request: &'a RecommendRequest,
        cap: usize,
    ) -> PlanInput<'a> {
        PlanInput {
            owned,
            wishlist,
            featured,
            memories: &[],
            log: &[],
            request,
            now: NOW,
            cap,
        }
    }

    #[test]
    fn planning_shares_the_cap_between_sources() {
        let owned_games: Vec<OwnedGame> = (1..=100).map(|i| owned(i, "g", 0)).collect();
        let wishlist: Vec<WishlistItem> = (200..203)
            .map(|i| WishlistItem {
                app_id: AppId(i),
                priority: 203 - i,
                added_at: None,
            })
            .collect();
        let featured = FeaturedLists {
            specials: (300..340).map(AppId).collect(),
            top_sellers: vec![AppId(1), AppId(300)],
            ..FeaturedLists::default()
        };
        let request = RecommendRequest::default();
        let plan = plan_candidates(&plan(&owned_games, &wishlist, &featured, &request, 30));
        // The wishlist in priority order, then its unused share goes on.
        assert_eq!(plan.ids[..3], [AppId(202), AppId(201), AppId(200)]);
        let store = plan.ids.iter().filter(|id| id.0 >= 300).count();
        assert_eq!((plan.ids.len(), store), (20, 17));
        // The backlog is handed over whole, with its share of the cap.
        assert_eq!((plan.backlog.len(), plan.backlog_budget), (100, 10));
        assert_eq!(plan.caveats.len(), 1);
        assert!(plan.caveats[0].contains("Only 17 of 40 store candidates"));
    }

    /// What the catalog would have cached after looking these games up.
    fn pages(ids: &[AppId], fetched_at: UnixSeconds, stale: bool) -> Vec<CatalogApp> {
        ids.iter()
            .map(|id| CatalogApp {
                app: store_app(id.0, "g", SOULS),
                fetched_at,
                stale,
            })
            .collect()
    }

    /// The backlog lookups of one call, given what the cache holds.
    fn lookups(
        owned: &[OwnedGame],
        planned: &CandidatePlan,
        cached: &[CatalogApp],
        now: UnixSeconds,
    ) -> BacklogPlan {
        plan_backlog(&BacklogPlanInput {
            pool: &planned.backlog,
            owned,
            cached,
            missing: &[],
            ranked: &[],
            budget: planned.backlog_budget,
            now,
        })
    }

    #[test]
    fn planning_adds_anchors_and_respects_sources() {
        let owned_games = vec![owned(1, "g", 0), owned(2, "played", 600)];
        let request = RecommendRequest {
            sources: vec![RecommendationSource::Backlog],
            similar_to: vec![AppId(2), AppId(77)],
            ..RecommendRequest::default()
        };
        let featured = FeaturedLists {
            specials: vec![AppId(50)],
            ..FeaturedLists::default()
        };
        let planned = plan_candidates(&plan(&owned_games, &[], &featured, &request, 10));
        assert_eq!(planned.ids, [AppId(2), AppId(77)]);
        assert_eq!(
            (planned.backlog.as_slice(), planned.backlog_budget),
            (&[AppId(1)][..], 1)
        );
        assert!(planned.caveats.is_empty());
        let nothing = plan_candidates(&plan(&owned_games, &[], &featured, &request, 0));
        assert_eq!(nothing.ids, [AppId(2), AppId(77)]);
        assert_eq!(nothing.backlog_budget, 0);
    }

    fn backlog_only() -> RecommendRequest {
        RecommendRequest {
            sources: vec![RecommendationSource::Backlog],
            ..RecommendRequest::default()
        }
    }

    #[test]
    fn the_backlog_choice_is_not_the_highest_app_ids() {
        let owned_games: Vec<OwnedGame> = (1..=1000).map(|i| owned(i, "g", 0)).collect();
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        let planned = plan_candidates(&plan(&owned_games, &[], &featured, &request, 100));
        let chosen = lookups(&owned_games, &planned, &[], NOW);
        assert_eq!((chosen.ids.len(), chosen.lookups), (100, 100));
        let newest = chosen.ids.iter().filter(|id| id.0 > 900).count();
        assert!(newest < 30, "{newest} of the 100 newest ids were chosen");
        let oldest = chosen.ids.iter().filter(|id| id.0 <= 500).count();
        assert!((30..=70).contains(&oldest), "{oldest} from the older half");
        // The same day gives the same choice.
        assert_eq!(chosen, lookups(&owned_games, &planned, &[], NOW));
    }

    #[test]
    fn a_catalog_that_remembers_nothing_is_walked_through_day_by_day() {
        let owned_games: Vec<OwnedGame> = (1..=1000).map(|i| owned(i, "g", 0)).collect();
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        let mut seen = BTreeSet::new();
        for day in 0..12 {
            let mut input = plan(&owned_games, &[], &featured, &request, 100);
            input.now = NOW + day * DAY;
            let planned = plan_candidates(&input);
            let chosen = lookups(&owned_games, &planned, &[], input.now);
            assert_eq!(chosen.ids.len(), 100);
            seen.extend(chosen.ids);
        }
        assert_eq!(seen.len(), 1000, "12 days of 100 cover all 1,000");
    }

    #[test]
    fn a_catalog_that_remembers_is_examined_completely_in_a_few_calls() {
        // Ten calls of 100 lookups examine 1,000 games, on one day: every
        // lookup goes to a game that was never looked up before.
        let owned_games: Vec<OwnedGame> = (1..=1000).map(|i| owned(i, "g", 0)).collect();
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        let planned = plan_candidates(&plan(&owned_games, &[], &featured, &request, 100));
        let mut cached: Vec<AppId> = Vec::new();
        for call in 1..=10 {
            let chosen = lookups(&owned_games, &planned, &pages(&cached, NOW, false), NOW);
            assert_eq!(chosen.lookups, 100, "call {call}");
            // What is fresh in the cache is asked for again: it is free.
            assert_eq!(chosen.ids.len(), cached.len() + 100, "call {call}");
            cached = chosen.ids;
        }
        assert_eq!(cached.iter().collect::<BTreeSet<_>>().len(), 1000);
        // From then on every call sees the whole backlog and looks
        // nothing up.
        let settled = lookups(&owned_games, &planned, &pages(&cached, NOW, false), NOW);
        assert_eq!((settled.ids.len(), settled.lookups), (1000, 0));
    }

    #[test]
    fn expired_pages_are_refreshed_best_first_and_never_stop_the_exploring() {
        let owned_games: Vec<OwnedGame> = (1..=1000).map(|i| owned(i, "g", 0)).collect();
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        let planned = plan_candidates(&plan(&owned_games, &[], &featured, &request, 100));
        // 400 games were looked up a day ago; their pages have expired.
        let known: Vec<AppId> = (1..=400).map(AppId).collect();
        let cached = pages(&known, NOW - DAY, true);
        // The ranking from those pages prefers the highest ids.
        let ranked: Vec<AppId> = known.iter().rev().copied().collect();
        let chosen = plan_backlog(&BacklogPlanInput {
            pool: &planned.backlog,
            owned: &owned_games,
            cached: &cached,
            missing: &[],
            ranked: &ranked,
            budget: 100,
            now: NOW,
        });
        assert_eq!((chosen.ids.len(), chosen.lookups), (100, 100));
        // Half of the lookups refresh the best-ranked known games...
        assert_eq!(chosen.ids[..50], ranked[..50]);
        // ...and the other half goes to games never looked up.
        assert!(chosen.ids[50..].iter().all(|id| id.0 > 400));

        // Once everything is known, the lookups keep the best current
        // and then renew the oldest pages.
        let all: Vec<AppId> = (1..=1000).map(AppId).collect();
        let mut cached = pages(&all, NOW - DAY, true);
        cached[0].fetched_at = NOW - 5 * DAY;
        let ranked: Vec<AppId> = all.iter().rev().take(300).copied().collect();
        let chosen = plan_backlog(&BacklogPlanInput {
            pool: &planned.backlog,
            owned: &owned_games,
            cached: &cached,
            missing: &[],
            ranked: &ranked,
            budget: 100,
            now: NOW,
        });
        assert_eq!(chosen.ids, ranked[..100]);
        let chosen = plan_backlog(&BacklogPlanInput {
            pool: &planned.backlog,
            owned: &owned_games,
            cached: &cached,
            missing: &[],
            ranked: &ranked[..10],
            budget: 100,
            now: NOW,
        });
        assert_eq!(chosen.ids[..10], ranked[..10]);
        assert_eq!(chosen.ids[10], AppId(1), "the oldest page is renewed next");
        assert_eq!(chosen.lookups, 100);
    }

    #[test]
    fn games_without_a_store_page_are_not_looked_up_again() {
        let owned_games: Vec<OwnedGame> = (1..=30).map(|i| owned(i, "g", 0)).collect();
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        let planned = plan_candidates(&plan(&owned_games, &[], &featured, &request, 10));
        let gone: Vec<AppId> = (1..=25).map(AppId).collect();
        let chosen = plan_backlog(&BacklogPlanInput {
            pool: &planned.backlog,
            owned: &owned_games,
            cached: &[],
            missing: &gone,
            ranked: &[],
            budget: 10,
            now: NOW,
        });
        assert_eq!(chosen.ids, (26..=30).map(AppId).collect::<Vec<_>>());
        assert_eq!(chosen.lookups, 5);
    }

    #[test]
    fn backlog_coverage_is_stated_until_it_is_complete() {
        let partial = backlog_caveat(BacklogCoverage {
            examined: 412,
            total: 1154,
        });
        assert_eq!(
            partial.as_deref(),
            Some(
                "412 of 1,154 backlog games have been examined so far; the rest will be examined over the next calls, and what was examined is kept."
            )
        );
        let complete = BacklogCoverage {
            examined: 1154,
            total: 1154,
        };
        assert_eq!(backlog_caveat(complete), None);
    }

    #[test]
    fn games_leaving_the_backlog_do_not_make_the_walk_skip_others() {
        // What was looked at on a day leaves the pool before the next
        // (as if all of it had been shown or played). The walk still
        // reaches every game.
        let mut owned_games: Vec<OwnedGame> = (1..=1000).map(|i| owned(i, "g", 0)).collect();
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        let mut seen = BTreeSet::new();
        for day in 0..12 {
            let mut input = plan(&owned_games, &[], &featured, &request, 100);
            input.now = NOW + day * DAY;
            let planned = plan_candidates(&input);
            let chosen = lookups(&owned_games, &planned, &[], input.now);
            seen.extend(chosen.ids.iter().copied());
            owned_games.retain(|g| !chosen.ids.contains(&g.app_id));
        }
        assert!(
            owned_games.is_empty(),
            "{} never looked at",
            owned_games.len()
        );
        assert_eq!(seen.len(), 1000);
    }

    #[test]
    fn shown_dismissed_and_rated_games_take_no_slot_in_the_plan() {
        let owned_games: Vec<OwnedGame> = (1..=300).map(|i| owned(i, "g", 0)).collect();
        let wishlist: Vec<WishlistItem> = (400..=403)
            .map(|i| WishlistItem {
                app_id: AppId(i),
                priority: 0,
                added_at: None,
            })
            .collect();
        let featured = FeaturedLists::default();
        let entry = |id: u32, outcome| RecommendationLogEntry {
            app_id: AppId(id),
            at: NOW - DAY,
            outcome,
        };
        // Shown: 1..=100 and wishlist 400. Dismissed: 101..=110 and 401.
        let mut log: Vec<RecommendationLogEntry> = (1..=100)
            .map(|id| entry(id, RecommendationOutcome::Shown))
            .collect();
        log.push(entry(400, RecommendationOutcome::Shown));
        log.extend((101..=110).map(|id| entry(id, RecommendationOutcome::Dismissed)));
        log.push(entry(401, RecommendationOutcome::Dismissed));
        let feedback = |id: &str, app: u32, verdict| Memory {
            id: MemoryId(id.to_owned()),
            text: "user statement".to_owned(),
            rule: Some(Rule::GameFeedback {
                app_id: AppId(app),
                name: "g".to_owned(),
                verdict,
            }),
            source: MemorySource::Conversation,
            created_at: NOW - 10,
            updated_at: NOW - 10,
            expires_at: None,
        };
        let memories = [
            feedback("a", 111, GameVerdict::Loved),
            feedback("b", 112, GameVerdict::Mixed),
            feedback("c", 113, GameVerdict::Disliked),
            feedback("d", 402, GameVerdict::NotInterested),
        ];
        let request = RecommendRequest::default();
        let mut input = plan(&owned_games, &wishlist, &featured, &request, 500);
        (input.log, input.memories) = (&log, &memories);
        let planned = plan_candidates(&input);
        // 300 backlog games minus 100 shown, 10 dismissed and 3 rated;
        // of the wishlist only 403 is left.
        assert_eq!(planned.backlog.len(), 187);
        assert!(planned.backlog.iter().all(|id| id.0 > 113));
        assert_eq!(planned.ids, [AppId(403)]);
        assert_eq!(
            planned.caveats,
            [
                "101 games were left out for having been recommended in the last 21 days; set allow_repeats to include them."
            ]
        );
        // With repeats allowed the shown ones are candidates again; the
        // dismissed and the rated ones are not.
        let repeats = RecommendRequest {
            allow_repeats: true,
            ..RecommendRequest::default()
        };
        input.request = &repeats;
        let planned = plan_candidates(&input);
        assert_eq!(planned.backlog.len(), 287);
        assert!(planned.ids.contains(&AppId(400)) && !planned.ids.contains(&AppId(401)));
        assert!(planned.caveats.is_empty());
        // A cap smaller than the backlog is filled with games that can
        // still be shown, not with the 100 that were shown yesterday.
        input.request = &request;
        input.cap = 60;
        let planned = plan_candidates(&input);
        assert_eq!(planned.backlog_budget, 59);
        let chosen = lookups(&owned_games, &planned, &[], NOW);
        assert_eq!(chosen.ids.len(), 59);
        assert!(chosen.ids.iter().all(|id| id.0 > 113));
    }

    #[test]
    fn recent_tries_and_sequels_are_looked_up_first() {
        let mut owned_games: Vec<OwnedGame> = (1..=400).map(|i| owned(i, "Filler", 0)).collect();
        owned_games.push(OwnedGame {
            last_played: Some(NOW - 400 * DAY),
            ..owned(900, "Hades", 80 * 60)
        });
        owned_games.push(OwnedGame {
            last_played: Some(NOW - 30 * DAY),
            ..owned(901, "DARK SOULS: Remastered", 12 * 60)
        });
        owned_games.push(owned(950, "Hades II", 0));
        owned_games.push(owned(951, "Dark Souls III", 0));
        owned_games.push(owned(952, "Darkest Dungeon", 0));
        owned_games.push(OwnedGame {
            last_played: Some(NOW - 20 * DAY),
            ..owned(953, "Tried Last Month", 40)
        });
        owned_games.push(OwnedGame {
            last_played: Some(NOW - 300 * DAY),
            ..owned(954, "Tried Last Year", 40)
        });
        let (featured, request) = (FeaturedLists::default(), backlog_only());
        for day in 0..30 {
            let mut input = plan(&owned_games, &[], &featured, &request, 20);
            input.now = NOW + day * DAY;
            let planned = plan_candidates(&input);
            let chosen = lookups(&owned_games, &planned, &[], input.now);
            assert_eq!(chosen.ids.len(), 20);
            // The sequel to the most played series first, then the other
            // series, then the recent try: every day.
            assert_eq!(
                chosen.ids[..3],
                [AppId(950), AppId(951), AppId(953)],
                "day {day}"
            );
        }
        // "Darkest Dungeon" is not a Dark Souls game, and a try from last
        // year is not recent: both wait for their turn in the rotation.
        let planned = plan_candidates(&plan(&owned_games, &[], &featured, &request, 20));
        let chosen = lookups(&owned_games, &planned, &[], NOW);
        assert!(!chosen.ids[..3].contains(&AppId(952)));
        assert_eq!(series_stem("DARK SOULS: Remastered"), ["dark", "souls"]);
        assert_eq!(series_stem("Dark Souls III"), ["dark", "souls"]);
        assert_eq!(series_stem("Hades II"), ["hades"]);
        assert!(!is_distinctive(&series_stem("It 2")));
    }

    #[test]
    fn rated_games_are_not_backlog_candidates() {
        let feedback = |app: u32, verdict| Rule::GameFeedback {
            app_id: AppId(app),
            name: "game".to_owned(),
            verdict,
        };
        let world = World::souls_fan()
            .backlog(store_app(10, "Loved Elsewhere", SOULS))
            .backlog(store_app(11, "Liked Briefly", SOULS))
            .backlog(store_app(12, "Mixed Feelings", SOULS))
            .backlog(store_app(13, "Untouched", SOULS))
            .remember("m1", feedback(10, GameVerdict::Loved))
            .remember("m2", feedback(11, GameVerdict::Liked))
            .remember("m3", feedback(12, GameVerdict::Mixed));
        let set = world.default_run();
        assert_eq!(names(&set), ["Untouched"]);
    }

    #[test]
    fn hours_in_reasons_are_pluralised() {
        let mut world = World::souls_fan().backlog(store_app(10, "Barely Tried", SOULS));
        world.owned.last_mut().unwrap().playtime_minutes = 60;
        world.owned[0].playtime_minutes = 60 * 400;
        let set = world.default_run();
        let reasons = set.items[0].reasons.join(" ");
        assert!(reasons.contains("played it for only 1 hour."), "{reasons}");
        assert!(!reasons.contains("1 hours"), "{reasons}");
        assert!(
            reasons.contains("which you played for 400 hours"),
            "{reasons}"
        );
    }

    #[test]
    fn a_narrow_profile_is_called_narrow_not_too_small() {
        let mut world = World::default();
        world.owned.push(OwnedGame {
            playtime_2weeks_minutes: 600,
            ..owned(1, "Arena", 4_000 * 60)
        });
        world
            .apps
            .push(store_app(1, "Arena", &["MOBA", "Strategy", "Team-Based"]));
        let world = world
            .store(store_app(
                10,
                "Other Arena",
                &["MOBA", "Team-Based", "Competitive"],
            ))
            .store(store_app(11, "Cosy Farm", FARM));
        let set = world.default_run();
        assert_eq!(names(&set), ["Other Arena", "Cosy Farm"]);
        assert!(set.items[0].score > set.items[1].score + 15);
        assert!(!set.caveats.iter().any(|c| c.contains("too small")));
        assert!(
            set.caveats.iter().any(|c| c.contains("profile is narrow")),
            "{:?}",
            set.caveats
        );
    }
}
