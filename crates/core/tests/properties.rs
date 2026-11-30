//! Property-style checks: whatever Steam, the price tracker or the memory
//! store hand over, the advisor answers without panicking, every score
//! stays on its scale, and hard rules hold.
//!
//! The worlds are generated from seeds by a small deterministic generator,
//! so a failure names the seed that reproduces it.
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;

use common::{DAY, QUIET, World, player};
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress};
use steam_mcp_core::constraints::Constraints;
use steam_mcp_core::memory::{
    GameVerdict, Memory, MemoryFilter, MemorySource, NewMemory, PlatformRequirement,
    RecommendationLogEntry, RecommendationOutcome, Rule, Sentiment,
};
use steam_mcp_core::model::{
    AppKind, Availability, DeckCompat, FeaturedLists, OwnedGame, Platforms, Price, PriceHistory,
    PricePoint, Release, ReviewSummary, StoreApp, WishlistItem,
};
use steam_mcp_core::output::{
    BuyAdvice, DealRequest, DealSet, LibraryQuery, LibrarySort, LibraryStatus, RecommendRequest,
    RecommendationSet, RecommendationSource, TasteProfile, Verdict,
};
use steam_mcp_core::ports::MemoryStore;
use steam_mcp_core::quality::{popularity, quality, wilson_lower_bound};
use steam_mcp_core::recommend::{DISMISSED_WINDOW_SECONDS, REPEAT_WINDOW_SECONDS};
use steam_mcp_core::sales::{SalePhase, Season, describe_upcoming, outlook};
use steam_mcp_core::service::MAX_ADVICE_APPS;
use steam_mcp_core::taste::TasteModel;
use steam_mcp_core::testing::{FakeSteam, owned, store_app};
use steam_mcp_core::{AppId, Error, library};

/// How many generated worlds each property is checked against.
const SEEDS: u64 = 150;

/// SplitMix64: tiny, well distributed and reproducible from a seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`; 0 when `n` is 0.
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    fn some<T>(&mut self, percent: u64, value: impl FnOnce(&mut Rng) -> T) -> Option<T> {
        self.chance(percent).then(|| value(self))
    }
}

/// Trait names as Steam might send them: ordinary, near-duplicates in
/// other spellings, generic ones, and junk.
const NAMES: &[&str] = &[
    "Souls-like",
    "souls like",
    "Dark Fantasy",
    "Action RPG",
    "RPG",
    "Action",
    "Indie",
    "Singleplayer",
    "Co-op",
    "Online Co-Op",
    "Horror",
    "Farming Sim",
    "Relaxing",
    "Puzzle",
    "Roguelike",
    "Roguelite",
    "Strategy",
    "Visual Novel",
    "FromSoftware",
    "Full controller support",
    "",
    "   ",
    "!!!",
    "s",
    "日本語のタグ",
    "A tag that goes on for far longer than any tag on the store ever would, on and on and on",
];

const CURRENCIES: &[&str] = &["USD", "EUR", "usd", "", "JPY"];

fn names(rng: &mut Rng, at_most: u64) -> Vec<String> {
    (0..rng.below(at_most + 1))
        .map(|_| (*rng.pick(NAMES)).to_owned())
        .collect()
}

/// A price that may be inconsistent in every way an upstream could manage.
fn any_price(rng: &mut Rng) -> Price {
    let initial_cents = match rng.below(5) {
        0 => 0,
        1 => u64::MAX,
        _ => rng.below(20_000),
    };
    let discount_percent = *rng.pick(&[0, 0, 10, 33, 50, 75, 90, 100, 255]);
    let final_cents = match rng.below(6) {
        0 => 0,
        1 => initial_cents,
        2 => initial_cents.saturating_add(500),
        _ => initial_cents / 100 * u64::from(100 - discount_percent.min(100)),
    };
    Price {
        currency: (*rng.pick(CURRENCIES)).to_owned(),
        initial_cents,
        final_cents,
        discount_percent,
        discount_ends_at: rng.some(20, |r| QUIET + r.below(10) as i64 * DAY - 2 * DAY),
    }
}

fn any_reviews(rng: &mut Rng) -> Option<ReviewSummary> {
    let (positive, negative) = match rng.below(8) {
        0 => return None,
        1 => (0, 0),
        2 => (u32::MAX, u32::MAX),
        3 => (rng.below(50) as u32, rng.below(50) as u32),
        4 => (0, rng.below(5_000) as u32),
        _ => (rng.below(200_000) as u32, rng.below(40_000) as u32),
    };
    Some(ReviewSummary {
        positive,
        negative,
        label: rng.some(50, |_| "Mostly Something".to_owned()),
    })
}

fn any_app(rng: &mut Rng, id: u32, universe: u32) -> StoreApp {
    let kind = *rng.pick(&[
        AppKind::Game,
        AppKind::Game,
        AppKind::Game,
        AppKind::Game,
        AppKind::Dlc,
        AppKind::Demo,
        AppKind::Software,
        AppKind::Soundtrack,
        AppKind::Other,
    ]);
    StoreApp {
        app_id: AppId(id),
        name: if rng.chance(5) {
            String::new()
        } else {
            format!("Game {}", id % 7)
        },
        kind,
        short_description: rng.some(30, |_| "A game.".to_owned()),
        is_free: rng.chance(15),
        price: rng.some(80, any_price),
        availability: *rng.pick(&[
            Availability::Available,
            Availability::Available,
            Availability::Available,
            Availability::Available,
            Availability::Available,
            Availability::Available,
            Availability::NotSoldInCountry,
            Availability::Delisted,
        ]),
        release: Release {
            date: rng.some(70, |r| {
                (*r.pick(&["2020-01-01", "soon", "", "2031-13-45"])).to_owned()
            }),
            coming_soon: rng.chance(10),
            early_access: rng.chance(10),
        },
        developers: names(rng, 2),
        publishers: names(rng, 2),
        genres: names(rng, 3),
        features: names(rng, 3),
        tags: names(rng, 9),
        platforms: Platforms {
            windows: rng.chance(90),
            mac: rng.chance(30),
            linux: rng.chance(30),
        },
        deck: rng.some(60, |r| {
            *r.pick(&[
                DeckCompat::Unsupported,
                DeckCompat::Unknown,
                DeckCompat::Playable,
                DeckCompat::Verified,
            ])
        }),
        reviews: any_reviews(rng),
        recent_reviews: any_reviews(rng),
        metacritic: rng.some(30, |r| r.below(256) as u8),
        header_image: None,
        parent_app: rng.some(10, |r| AppId(r.below(u64::from(universe)) as u32)),
    }
}

fn any_owned(rng: &mut Rng, id: u32) -> OwnedGame {
    let playtime_minutes = match rng.below(10) {
        0..=2 => 0,
        3 => rng.below(120) as u32,
        4 => u32::MAX,
        _ => rng.below(60 * 2_000) as u32,
    };
    OwnedGame {
        playtime_2weeks_minutes: if rng.chance(15) {
            rng.below(5_000) as u32
        } else {
            0
        },
        last_played: match rng.below(6) {
            0 => None,
            1 => Some(0),
            2 => Some(QUIET + 400 * DAY),
            3 => Some(i64::MIN),
            _ => Some(QUIET - rng.below(4_000) as i64 * DAY),
        },
        playtime_deck_minutes: rng.below(3) as u32 * 1_000,
        ..owned(id, &format!("Owned {}", id % 5), playtime_minutes)
    }
}

fn any_rule(rng: &mut Rng, universe: u32) -> Rule {
    match rng.below(6) {
        0 | 1 => Rule::Taste {
            subject: (*rng.pick(NAMES)).to_owned(),
            sentiment: *rng.pick(&[
                Sentiment::Love,
                Sentiment::Like,
                Sentiment::Dislike,
                Sentiment::Avoid,
            ]),
        },
        2 => Rule::GameFeedback {
            app_id: AppId(rng.below(u64::from(universe) + 5) as u32),
            name: "as the model spelled it".to_owned(),
            verdict: *rng.pick(&[
                GameVerdict::Loved,
                GameVerdict::Liked,
                GameVerdict::Mixed,
                GameVerdict::Disliked,
                GameVerdict::NotInterested,
            ]),
        },
        3 => Rule::Budget {
            max_price_cents: *rng.pick(&[0, 999, 2_000, u64::MAX]),
            currency: (*rng.pick(CURRENCIES)).to_owned(),
        },
        4 => {
            let percent = *rng.pick(&[0, 50, 100, 255]);
            if rng.chance(50) {
                Rule::MinDiscount { percent }
            } else {
                Rule::MinReviewScore { percent }
            }
        }
        _ => Rule::Platform {
            require: *rng.pick(&[
                PlatformRequirement::Windows,
                PlatformRequirement::Mac,
                PlatformRequirement::Linux,
                PlatformRequirement::DeckVerified,
                PlatformRequirement::DeckPlayable,
            ]),
        },
    }
}

/// One item for each id in `1..=universe` that a coin flip keeps.
fn sample<T>(
    rng: &mut Rng,
    universe: u32,
    percent: u64,
    make: impl Fn(&mut Rng, u32) -> T,
) -> Vec<T> {
    let mut items = Vec::new();
    for id in 1..=universe {
        if rng.chance(percent) {
            items.push(make(rng, id));
        }
    }
    items
}

fn any_ids(rng: &mut Rng, at_most: u64, universe: u32) -> Vec<AppId> {
    (0..rng.below(at_most + 1))
        .map(|_| AppId(rng.below(u64::from(universe) + 5) as u32))
        .collect()
}

fn any_request(rng: &mut Rng, universe: u32) -> RecommendRequest {
    let all = [
        RecommendationSource::Backlog,
        RecommendationSource::Wishlist,
        RecommendationSource::Store,
        RecommendationSource::Similar,
    ];
    RecommendRequest {
        sources: (0..rng.below(4)).map(|_| *rng.pick(&all)).collect(),
        similar_to: if rng.chance(25) {
            any_ids(rng, 3, universe)
        } else {
            Vec::new()
        },
        include_traits: if rng.chance(30) {
            names(rng, 3)
        } else {
            Vec::new()
        },
        exclude_traits: if rng.chance(30) {
            names(rng, 3)
        } else {
            Vec::new()
        },
        max_price_cents: rng.some(25, |r| *r.pick(&[0, 1_000, u64::MAX])),
        on_sale_only: rng.chance(15),
        allow_repeats: rng.chance(30),
        limit: *rng.pick(&[0, 1, 3, 8, 8, 8, 25, 10_000]),
    }
}

/// Everything a generated world consists of, kept for checking answers.
struct Generated {
    apps: Vec<StoreApp>,
    owned: Vec<OwnedGame>,
    wishlist: Vec<WishlistItem>,
    featured: FeaturedLists,
    log: Vec<RecommendationLogEntry>,
    world: World,
}

impl Generated {
    fn app(&self, id: AppId) -> Option<&StoreApp> {
        self.apps.iter().find(|app| app.app_id == id)
    }

    fn owned(&self, id: AppId) -> Option<&OwnedGame> {
        self.owned.iter().find(|game| game.app_id == id)
    }

    fn logged(&self, id: AppId, window: i64, dismissed: bool) -> bool {
        self.log.iter().any(|entry| {
            entry.app_id == id
                && (entry.outcome == RecommendationOutcome::Dismissed) == dismissed
                && QUIET - entry.at <= window
        })
    }
}

/// Builds the world of one seed. Sizes range from empty to a few dozen
/// games; a tenth of the worlds have no library at all.
async fn generate(seed: u64) -> Generated {
    let mut rng = Rng(seed);
    let universe = rng.below(60) as u32;
    // A few apps are unknown to the store, as delisted games are.
    let apps = sample(&mut rng, universe, 85, |rng, id| any_app(rng, id, universe));
    let owned = if rng.chance(10) {
        Vec::new()
    } else {
        sample(&mut rng, universe + 3, 45, any_owned)
    };
    let wishlist: Vec<WishlistItem> = any_ids(&mut rng, 12, universe)
        .into_iter()
        .map(|app_id| WishlistItem {
            app_id,
            priority: rng.below(6) as u32,
            added_at: rng.some(60, |r| QUIET - r.below(3_000) as i64 * DAY + 100 * DAY),
        })
        .collect();
    let featured = FeaturedLists {
        specials: any_ids(&mut rng, 10, universe),
        top_sellers: any_ids(&mut rng, 10, universe),
        new_releases: any_ids(&mut rng, 6, universe),
        coming_soon: any_ids(&mut rng, 6, universe),
        most_played: any_ids(&mut rng, 6, universe),
    };

    let steam = FakeSteam::new()
        .with_library(player(), owned.clone())
        .with_apps(apps.clone())
        .with_featured(featured.clone());
    steam
        .wishlists
        .lock()
        .unwrap()
        .insert(player(), wishlist.clone());
    for id in any_ids(&mut rng, 10, universe) {
        let point = |rng: &mut Rng| PricePoint {
            currency: (*rng.pick(CURRENCIES)).to_owned(),
            cents: *rng.pick(&[0, 1, 499, 1_999, u64::MAX]),
            discount_percent: rng.below(256) as u8,
            at: rng.some(70, |r| *r.pick(&[0, QUIET - 100 * DAY, i64::MAX, i64::MIN])),
            shop: "Steam".to_owned(),
        };
        let history = PriceHistory {
            steam_low: rng.some(70, point),
            all_time_low: rng.some(50, point),
            best_current_elsewhere: rng.some(30, point),
        };
        steam.price_history.lock().unwrap().insert(id, history);
    }
    let world = World::on(Arc::new(steam));

    // Half the memories go through the advisor, which may reject them;
    // the other half are written straight to the store, as an older
    // version or an import might have left them.
    for index in 0..rng.below(9) {
        let memory = NewMemory {
            text: format!("statement {index}"),
            rule: rng.some(85, |r| any_rule(r, universe)),
            source: MemorySource::Conversation,
            expires_at: rng.some(20, |r| QUIET + r.below(20) as i64 * DAY - 5 * DAY),
        };
        if rng.chance(50) {
            match world.advisor.remember(player(), memory).await {
                Ok(_) | Err(Error::InvalidInput(_) | Error::NotFound(_)) => {}
                Err(other) => panic!("seed {seed}: remember failed with {other:?}"),
            }
        } else {
            world.memories.save(player(), memory).await.unwrap();
        }
    }
    let log: Vec<RecommendationLogEntry> = any_ids(&mut rng, 8, universe)
        .into_iter()
        .map(|app_id| RecommendationLogEntry {
            app_id,
            at: QUIET - rng.below(250) as i64 * DAY,
            outcome: *rng.pick(&[
                RecommendationOutcome::Shown,
                RecommendationOutcome::Dismissed,
                RecommendationOutcome::Accepted,
            ]),
        })
        .collect();
    world
        .memories
        .log_recommendations(player(), &log)
        .await
        .unwrap();

    Generated {
        apps,
        owned,
        wishlist,
        featured,
        log,
        world,
    }
}

async fn active_memories(world: &World) -> Vec<Memory> {
    world
        .advisor
        .memories(player(), &MemoryFilter::default())
        .await
        .unwrap()
}

fn unit(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

fn check_profile(seed: u64, profile: &TasteProfile) {
    for like in &profile.likes {
        assert!(
            like.score > 0.0 && like.score <= 1.0,
            "seed {seed}: {like:?}"
        );
    }
    for dislike in &profile.dislikes {
        assert!(
            (-1.0..=0.0).contains(&dislike.score),
            "seed {seed}: {dislike:?}"
        );
    }
    for affinity in profile.likes.iter().chain(&profile.dislikes) {
        assert!(
            affinity.hours.is_finite() && affinity.hours >= 0.0,
            "seed {seed}"
        );
        assert!(affinity.examples.len() <= 3, "seed {seed}");
    }
    let (coverage, stats) = (&profile.coverage, &profile.stats);
    assert!(unit(coverage.hours_covered), "seed {seed}: {coverage:?}");
    assert!(
        coverage.games_with_metadata <= coverage.played_games,
        "seed {seed}"
    );
    assert!(unit(stats.top10_hours_share), "seed {seed}: {stats:?}");
    assert!(
        stats.total_hours.is_finite() && stats.median_played_hours.is_finite(),
        "seed {seed}"
    );
    assert_eq!(
        stats.played_games + stats.unplayed_games,
        stats.total_games,
        "seed {seed}"
    );
}

fn check_recommendations(
    seed: u64,
    world: &Generated,
    memories: &[Memory],
    request: &RecommendRequest,
    set: &RecommendationSet,
) {
    let context = format!("seed {seed}, request {request:?}");
    assert!(
        set.items.len() <= request.limit.clamp(1, 25),
        "{context}: too many items"
    );
    assert!(set.excluded.len() <= 5, "{context}");
    assert!(unit(set.coverage.hours_covered), "{context}");
    let ids: BTreeSet<AppId> = set.items.iter().map(|item| item.game.app_id).collect();
    assert_eq!(
        ids.len(),
        set.items.len(),
        "{context}: a game appears twice"
    );
    // The list is in pick order (each pick the best that is unlike the
    // ones before it), so only the head is the maximum.
    assert!(
        set.items
            .iter()
            .all(|item| item.score <= set.items[0].score),
        "{context}: the best is not first"
    );
    assert!(
        set.excluded.iter().all(|e| !ids.contains(&e.app_id)),
        "{context}: recommended and excluded at once"
    );

    for item in &set.items {
        let id = item.game.app_id;
        let context = format!("{context}, app {id}");
        assert!(item.score <= 100, "{context}");
        let app = world
            .app(id)
            .unwrap_or_else(|| panic!("{context}: no store data"));
        assert_eq!(app.kind, AppKind::Game, "{context}");
        assert!(!app.release.coming_soon, "{context}: unreleased");
        assert!(!request.similar_to.contains(&id), "{context}: an anchor");
        assert!(
            !world.logged(id, DISMISSED_WINDOW_SECONDS, true),
            "{context}: dismissed"
        );
        assert!(
            request.allow_repeats || !world.logged(id, REPEAT_WINDOW_SECONDS, false),
            "{context}: repeated"
        );
        match world.owned(id) {
            Some(game) => {
                assert!(library::is_backlog(game), "{context}: already played");
                assert!(item.game.owned.is_some(), "{context}");
            }
            None => assert!(
                app.is_free || app.price.is_some(),
                "{context}: cannot be bought"
            ),
        }
        let rejected = memories.iter().any(|memory| {
            matches!(
                &memory.rule,
                Some(Rule::GameFeedback { app_id, verdict, .. })
                    if *app_id == id
                        && matches!(verdict, GameVerdict::Disliked | GameVerdict::NotInterested)
            )
        });
        assert!(!rejected, "{context}: the player rejected this game");
        assert!(
            Constraints::compile(memories, QUIET)
                .check(app, world.owned(id).is_some())
                .is_none(),
            "{context}: violates a saved rule"
        );
        assert!(
            item.memory_ids
                .iter()
                .all(|id| memories.iter().any(|m| m.id == *id)),
            "{context}: cites a memory that is not active"
        );
    }
    for excluded in &set.excluded {
        assert!(!excluded.reason.is_empty(), "{context}");
        if let Some(id) = &excluded.memory_id {
            assert!(memories.iter().any(|m| m.id == *id), "{context}");
        }
    }
}

fn check_advice(seed: u64, world: &Generated, advice: &BuyAdvice) {
    let id = advice.game.app_id;
    let context = format!("seed {seed}, app {id}: {:?}", advice.verdict);
    let app = world.app(id).unwrap();
    if world.owned(id).is_some() {
        assert_eq!(advice.verdict, Verdict::AlreadyOwned, "{context}");
    } else if !matches!(app.kind, AppKind::Game | AppKind::Dlc) {
        // A soundtrack or a tool is described, never advised on.
        assert_eq!(advice.verdict, Verdict::NoAdvice, "{context}");
        assert!(advice.taste.is_none(), "{context}");
    } else if app.release.coming_soon {
        assert_eq!(advice.verdict, Verdict::NotReleased, "{context}");
    } else if app.is_free {
        assert_eq!(advice.verdict, Verdict::Free, "{context}");
    } else {
        assert!(
            !matches!(
                advice.verdict,
                Verdict::AlreadyOwned | Verdict::NotReleased | Verdict::Free
            ),
            "{context}"
        );
    }
    if matches!(advice.verdict, Verdict::BuyNow | Verdict::WaitForSale) {
        assert!(app.price.is_some(), "{context}: no price to judge");
    }
    assert!(
        !advice.factors.is_empty() || !advice.missing.is_empty(),
        "{context}: neither evidence nor what is missing"
    );
    assert!(
        advice.factors.iter().all(|f| (1..=3).contains(&f.weight)),
        "{context}"
    );
    assert!(
        advice
            .factors
            .windows(2)
            .all(|pair| pair[0].weight >= pair[1].weight),
        "{context}: not most important first"
    );
    assert!(
        advice.factors.iter().all(|f| !f.detail.is_empty()),
        "{context}"
    );
    if let Some(taste) = &advice.taste {
        assert!(taste.score <= 100, "{context}");
    }
    if let Some(sale) = &advice.next_major_sale {
        assert!(sale.is_estimate, "{context}");
    }
}

fn check_deals(seed: u64, world: &Generated, request: &DealRequest, set: &DealSet) {
    let context = format!("seed {seed}, request {request:?}");
    assert!(set.items.len() <= request.limit.clamp(1, 50), "{context}");
    assert!(
        set.items
            .windows(2)
            .all(|pair| pair[0].deal_score >= pair[1].deal_score),
        "{context}: not best first"
    );
    for deal in &set.items {
        let id = deal.game.app_id;
        assert!(
            deal.deal_score <= 100 && deal.taste_score.is_none_or(|s| s <= 100),
            "{context}"
        );
        assert!(world.owned(id).is_none(), "{context}: {id} is owned");
        let price = deal.game.price.as_ref().unwrap();
        assert!(price.is_discounted(), "{context}: {id} is not discounted");
        assert!(
            request
                .max_price_cents
                .is_none_or(|max| price.final_cents <= max),
            "{context}"
        );
        assert!(
            request
                .min_discount_percent
                .is_none_or(|min| price.discount_percent >= min),
            "{context}"
        );
        let wished = world.wishlist.iter().any(|w| w.app_id == id);
        let featured = world.featured.list_of(id).is_some();
        assert!(
            (request.include_wishlist && wished) || (request.include_store && featured),
            "{context}: {id} comes from nowhere"
        );
    }
}

/// What one generated world produced, to show the checks were not vacuous.
#[derive(Default)]
struct Outcome {
    /// Every answer as JSON, in the order asked.
    transcript: Vec<String>,
    recommended: usize,
    excluded: usize,
    deals: usize,
    likes: usize,
    verdicts: Vec<Verdict>,
}

/// Runs every use case against one generated world and checks the answers.
async fn exercise(seed: u64) -> Outcome {
    let generated = generate(seed).await;
    let world = &generated.world;
    let advisor = &world.advisor;
    let mut rng = Rng(seed ^ 0xA5A5_A5A5);
    let universe = generated.apps.len() as u32 + 5;
    let memories = active_memories(world).await;
    let mut outcome = Outcome::default();
    let mut transcript = Vec::new();
    let mut record = |value: serde_json::Value| transcript.push(value.to_string());

    let profile = advisor.profile(player()).await.unwrap();
    assert!(profile.top_games.len() <= 5, "seed {seed}");
    record(serde_json::to_value(&profile).unwrap());

    let query = LibraryQuery {
        status: *rng.pick(&[
            LibraryStatus::All,
            LibraryStatus::Played,
            LibraryStatus::Unplayed,
            LibraryStatus::Recent,
            LibraryStatus::Backlog,
        ]),
        sort: *rng.pick(&[
            LibrarySort::Playtime,
            LibrarySort::RecentPlaytime,
            LibrarySort::LastPlayed,
            LibrarySort::Name,
        ]),
        name_contains: rng.some(30, |r| (*r.pick(&["owned", "1", "", "zzz"])).to_owned()),
        min_hours: rng.some(20, |r| *r.pick(&[0.0, 1.5, f64::NAN, -3.0, f64::INFINITY])),
        max_hours: rng.some(20, |r| *r.pick(&[0.0, 100.0, f64::NAN, f64::NEG_INFINITY])),
        limit: *rng.pick(&[0, 1, 50, usize::MAX]),
        offset: *rng.pick(&[0, 0, 3, usize::MAX]),
    };
    let page = advisor.library(player(), &query).await.unwrap();
    assert!(
        page.items.len() <= query.limit.min(500)
            && page.total_matching as usize <= generated.owned.len(),
        "seed {seed}: {query:?}"
    );
    record(serde_json::to_value(&page).unwrap());
    let recent = advisor.recent_activity(player()).await.unwrap();
    assert!(
        recent.hours_last_2_weeks.is_finite(),
        "seed {seed}: {recent:?}"
    );
    record(serde_json::to_value(&recent).unwrap());

    for depth in [AnalysisDepth::Quick, AnalysisDepth::Full] {
        let profile = advisor
            .taste_profile(player(), depth, &NoProgress)
            .await
            .unwrap();
        check_profile(seed, &profile);
        outcome.likes += profile.likes.len();
        record(serde_json::to_value(&profile).unwrap());
    }

    for _ in 0..3 {
        let request = any_request(&mut rng, universe);
        let set = world.recommend(&request).await;
        check_recommendations(seed, &generated, &memories, &request, &set);
        outcome.recommended += set.items.len();
        outcome.excluded += set.excluded.len();
        record(serde_json::to_value(&set).unwrap());
    }

    let known: Vec<AppId> = generated.apps.iter().map(|app| app.app_id).collect();
    for chunk in known.chunks(MAX_ADVICE_APPS).take(6) {
        let advice = advisor.buy_advice(player(), chunk).await.unwrap().advice;
        assert_eq!(advice.len(), chunk.len(), "seed {seed}");
        for item in &advice {
            check_advice(seed, &generated, item);
            outcome.verdicts.push(item.verdict);
        }
        record(serde_json::to_value(&advice).unwrap());
    }
    for id in known.iter().take(4) {
        let report = advisor.game(player(), *id).await.unwrap();
        assert!(
            report.taste.as_ref().is_none_or(|t| t.score <= 100),
            "seed {seed}"
        );
        assert!(
            report.recent_review_percent.is_none_or(|p| p <= 100),
            "seed {seed}"
        );
        record(serde_json::to_value(&report).unwrap());
    }

    let request = DealRequest {
        include_wishlist: rng.chance(80),
        include_store: rng.chance(80),
        min_discount_percent: rng.some(30, |r| *r.pick(&[0, 50, 100, 255])),
        max_price_cents: rng.some(30, |r| *r.pick(&[0, 1_500, u64::MAX])),
        limit: *rng.pick(&[0, 5, 10, 10_000]),
    };
    let deals = advisor.deals(player(), &request).await.unwrap();
    check_deals(seed, &generated, &request, &deals);
    outcome.deals += deals.items.len();
    record(serde_json::to_value(&deals).unwrap());

    let limit = *rng.pick(&[0, 3, 10, 10_000]);
    let view = advisor.wishlist(player(), limit).await.unwrap();
    assert!(view.items.len() <= limit.clamp(1, 200), "seed {seed}");
    assert_eq!(view.total as usize, generated.wishlist.len(), "seed {seed}");
    assert!(view.on_sale <= view.total, "seed {seed}");
    assert!(
        view.items
            .iter()
            .all(|entry| entry.taste_score.is_none_or(|s| s <= 100)),
        "seed {seed}"
    );
    record(serde_json::to_value(&view).unwrap());

    outcome.transcript = transcript;
    outcome
}

#[tokio::test]
async fn generated_worlds_get_sane_answers() {
    let mut total = Outcome::default();
    for seed in 0..SEEDS {
        let outcome = exercise(seed).await;
        total.recommended += outcome.recommended;
        total.excluded += outcome.excluded;
        total.deals += outcome.deals;
        total.likes += outcome.likes;
        total.verdicts.extend(outcome.verdicts);
    }
    // The generator must reach every kind of answer, or the checks above
    // would pass by saying nothing.
    assert!(
        total.recommended > 100,
        "{} recommendations",
        total.recommended
    );
    assert!(total.excluded > 100, "{} exclusions", total.excluded);
    assert!(total.deals > 10, "{} deals", total.deals);
    assert!(total.likes > 500, "{} liked traits", total.likes);
    for verdict in [
        Verdict::BuyNow,
        Verdict::WaitForSale,
        Verdict::Consider,
        Verdict::Skip,
        Verdict::AlreadyOwned,
        Verdict::NotReleased,
        Verdict::Free,
    ] {
        let seen = total.verdicts.iter().filter(|v| **v == verdict).count();
        assert!(seen >= 5, "{verdict:?} was reached {seen} times");
    }
}

#[tokio::test]
async fn generated_worlds_get_the_same_answers_every_time() {
    for seed in 0..20 {
        let (first, second) = (exercise(seed).await, exercise(seed).await);
        assert_eq!(first.transcript, second.transcript, "seed {seed}");
    }
}

#[tokio::test]
async fn nothing_at_all_is_a_valid_world() {
    let world = World::on(Arc::new(
        FakeSteam::new().with_library(player(), Vec::new()),
    ));
    let advisor = &world.advisor;

    let profile = advisor.profile(player()).await.unwrap();
    assert_eq!(profile.library.unwrap().total_games, 0);
    let taste = world.taste().await;
    assert!(taste.likes.is_empty() && taste.defining_games.is_empty());
    assert_eq!(taste.coverage.hours_covered, 0.0);
    assert!(
        world
            .recommend(&RecommendRequest::default())
            .await
            .items
            .is_empty()
    );
    let deals = advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert!(deals.items.is_empty());
    assert!(
        advisor
            .wishlist(player(), 10)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let page = advisor
        .library(player(), &LibraryQuery::default())
        .await
        .unwrap();
    assert_eq!(
        (page.items.len(), page.total_matching, page.next_offset),
        (0, 0, None)
    );
    let recent = advisor.recent_activity(player()).await.unwrap();
    assert!(recent.games.is_empty() && recent.previously_active.is_empty());
}

#[tokio::test]
async fn games_without_tags_reviews_or_prices_are_unknown_not_bad() {
    let bare = |id: u32, name: &str| {
        let mut app = store_app(id, name, &[]);
        app.reviews = None;
        app
    };
    let mut zero_price = bare(11, "Zero Price");
    zero_price.price = Some(steam_mcp_core::testing::price("USD", 0, 0));
    let mut zero_reviews = bare(12, "Zero Reviews");
    zero_reviews.reviews = Some(ReviewSummary {
        positive: 0,
        negative: 0,
        label: None,
    });
    let mut no_price = bare(13, "No Price");
    no_price.price = None;

    let mut script = common::Script::souls_fan()
        .store(bare(10, "Bare"))
        .store(zero_price)
        .store(zero_reviews)
        .store(no_price);
    // A library whose own games have no tags either.
    for id in 20..24 {
        script = script.played(bare(id, "Tagless Favourite"), 100, 10);
    }
    let world = script.start();

    let set = world.recommend(&RecommendRequest::default()).await;
    let listed: Vec<&str> = set.items.iter().map(|r| r.game.name.as_str()).collect();
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert!(
        !listed.contains(&"No Price"),
        "nothing can be said about buying it"
    );
    for item in &set.items {
        assert!(
            (40..=60).contains(&item.score),
            "unknown is the middle of the scale: {} scored {}",
            item.game.name,
            item.score
        );
        assert!(
            item.cautions
                .iter()
                .any(|c| c.starts_with("No tags or genres are available")),
            "{:?}",
            item.cautions
        );
    }

    let advice = world
        .advisor
        .buy_advice(player(), &[AppId(10), AppId(11), AppId(12), AppId(13)])
        .await
        .unwrap()
        .advice;
    for item in &advice[..3] {
        assert_eq!(item.verdict, Verdict::Consider, "{}", item.game.name);
        assert!(item.missing.iter().any(|m| m.starts_with("User reviews")));
        assert!(
            item.missing
                .iter()
                .any(|m| m.starts_with("Tags and genres"))
        );
    }
    // A released game without a price cannot be bought in this region:
    // there is no purchase to advise on. (This used to be Consider.)
    assert_eq!(advice[3].verdict, Verdict::NoAdvice, "{:#?}", advice[3]);
    assert!(
        advice[3]
            .missing
            .iter()
            .any(|m| m.starts_with("Current price")),
        "{:?}",
        advice[3].missing
    );
}

#[tokio::test]
async fn a_very_large_library_is_handled() {
    let mut rng = Rng(7);
    let apps = sample(&mut rng, 3_000, 100, |rng, id| any_app(rng, id, 3_000));
    let owned = sample(&mut rng, 2_500, 100, any_owned);
    let featured = FeaturedLists {
        top_sellers: (2_501..=3_000).map(AppId).collect(),
        ..FeaturedLists::default()
    };
    let steam = FakeSteam::new()
        .with_library(player(), owned)
        .with_apps(apps)
        .with_featured(featured);
    let world = World::on(Arc::new(steam));

    let full = world
        .advisor
        .taste_profile(player(), AnalysisDepth::Full, &NoProgress)
        .await
        .unwrap();
    check_profile(7, &full);
    assert!(full.coverage.complete);
    assert!(full.likes.len() <= 15 && full.coverage.played_games > 1_000);

    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(set.items.len(), 8);
    // A quick analysis looks at the 150 most played games by design:
    // that is a sample, stated as one, and not an incomplete answer.
    assert!(set.coverage.complete && !set.degraded);
    let sampled = set.coverage.sampled.expect("a quick analysis says so");
    assert_eq!(sampled.analysed, 150);
    assert_eq!(sampled.total, set.coverage.played_games);
    assert!(sampled.total > 1_000 && sampled.playtime_share > 0.15);
}

// ---------------------------------------------------------------------------
// The pure building blocks
// ---------------------------------------------------------------------------

#[test]
fn review_quality_is_bounded_and_rewards_evidence() {
    let mut rng = Rng(1);
    for _ in 0..5_000 {
        let total = match rng.below(4) {
            0 => rng.below(20) as u32,
            1 => u32::MAX,
            _ => rng.below(500_000) as u32,
        };
        let positive = rng.below(u64::from(total) + 1) as u32;
        let bound = wilson_lower_bound(positive, total);
        let share = if total == 0 {
            0.0
        } else {
            f64::from(positive) / f64::from(total)
        };
        assert!(
            unit(bound) && bound <= share + 1e-9,
            "{positive}/{total}: {bound}"
        );

        let reviews = ReviewSummary {
            positive,
            negative: total - positive,
            label: None,
        };
        assert!(unit(quality(Some(&reviews))) && unit(popularity(Some(&reviews))));
    }
    assert!(unit(quality(None)) && unit(popularity(None)));

    // The same share backed by more reviews never scores lower.
    for percent in [10_u32, 50, 80, 95, 100] {
        let bounds: Vec<f64> = [1_u32, 10, 100, 1_000, 100_000]
            .iter()
            .map(|scale| wilson_lower_bound(percent * scale, 100 * scale))
            .collect();
        assert!(
            bounds.windows(2).all(|pair| pair[0] <= pair[1]),
            "{percent}%: {bounds:?}"
        );
    }
}

#[test]
fn taste_scores_stay_on_their_scale_whatever_the_library_looks_like() {
    for seed in 0..SEEDS {
        let mut rng = Rng(seed);
        let universe = rng.below(40) as u32 + 1;
        let apps = sample(&mut rng, universe, 100, |rng, id| {
            any_app(rng, id, universe)
        });
        let owned = sample(&mut rng, universe, 60, any_owned);
        let memories: Vec<Memory> = (0..rng.below(8))
            .map(|index| Memory {
                id: steam_mcp_core::memory::MemoryId(format!("mem_{index}")),
                text: "statement".to_owned(),
                rule: Some(any_rule(&mut rng, universe)),
                source: MemorySource::Import,
                created_at: 0,
                updated_at: *rng.pick(&[0, QUIET - DAY, QUIET + DAY, i64::MAX]),
                expires_at: rng.some(20, |r| *r.pick(&[0, QUIET + DAY, i64::MIN])),
            })
            .collect();
        let now = *rng.pick(&[QUIET, 0, i64::MAX, i64::MIN]);

        let model = TasteModel::build(&owned, &apps, &memories, now);
        let again = TasteModel::build(&owned, &apps, &memories, now);
        check_profile(seed, &model.profile(library::stats(&owned), true, 15));
        for app in &apps {
            let fit = model.score(app);
            assert!(
                fit.score <= 100 && fit.unblocked_score <= 100,
                "seed {seed}"
            );
            assert_eq!(fit.score, again.score(app).score, "seed {seed}");
            if fit.blocked.is_none() {
                assert_eq!(fit.score, fit.unblocked_score, "seed {seed}");
            }
            let vector = model.vector(app);
            for other in apps.iter().take(5) {
                let similarity = vector.similarity(&model.vector(other));
                assert!(unit(similarity), "seed {seed}: {similarity}");
            }
            assert!(model.similar_played(app, 3).len() <= 3, "seed {seed}");
            assert!(model.taste_match(app).score <= 100, "seed {seed}");
        }
    }
}

#[test]
fn the_sale_calendar_always_has_a_next_sale_and_never_states_a_fact() {
    // Every day from 2015 to 2045.
    let start = 1_420_070_400_i64;
    for day in 0..(31 * 366) {
        let now = start + day * DAY;
        let calendar = outlook(now);
        let next = calendar
            .next
            .unwrap_or_else(|| panic!("no next sale at {now}"));
        // Only the sales on record (late 2023 to early 2026) are stated as
        // facts; everything else is an estimate and says so.
        let on_record = ("2023-12-21"..="2025-12-18").contains(&next.estimated_start.as_str());
        assert_eq!(next.is_estimate, !on_record, "{next:?}");
        assert_eq!(
            describe_upcoming(&next).contains("estimated"),
            next.is_estimate
        );
        assert!(
            next.days_until <= 155,
            "{}: {} days to the {}",
            now,
            next.days_until,
            next.name
        );
        if let Some(active) = calendar.active {
            assert!(active.days_left <= 18, "{active:?}");
            assert_eq!(active.describe().contains("estimated"), active.is_estimate);
            assert_eq!(active.margin_days == 0, !active.is_estimate);
            if !active.is_estimate {
                assert_eq!(active.phase, SalePhase::Running);
            }
        }
    }
    // Instants no calendar covers are answered with "unknown", not a panic.
    for beyond in [i64::MIN, i64::MAX] {
        let calendar = outlook(beyond);
        assert!(calendar.active.is_none() && calendar.next.is_none());
    }
    // The first and last seconds the calendar does cover (years -9999 and 9999).
    for edge in [-377_705_023_201, 253_402_207_200] {
        outlook(edge);
    }
    assert_eq!(Season::ALL.len(), 4);
}
