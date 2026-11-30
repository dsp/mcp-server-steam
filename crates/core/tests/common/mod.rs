//! The scripted world the integration tests run in: a fake Steam, an
//! in-memory memory store, a clock that stands still, and the real
//! [`SteamAdvisor`] on top of them.
//!
//! Each test binary uses a different part of this module.
#![allow(dead_code, clippy::unwrap_used)]

use std::sync::Arc;

use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress};
use steam_mcp_core::memory::{MemoryId, MemorySource, NewMemory, Rule};
use steam_mcp_core::model::{
    FeaturedLists, OwnedGame, PriceHistory, PricePoint, ReviewSummary, StoreApp, UnixSeconds,
};
use steam_mcp_core::output::{
    BuyAdvice, Factor, RecommendRequest, RecommendationSet, Signal, TasteProfile,
};
use steam_mcp_core::ports::{Catalog, Clock, MemoryStore, PlayerData, PriceHistoryProvider};
use steam_mcp_core::testing::{
    FakeSteam, FixedClock, InMemoryMemoryStore, owned, price, test_user,
};
use steam_mcp_core::{AdvisorConfig, AppId, SteamAdvisor, SteamId};

pub const DAY: i64 = 86_400;

/// 2026-08-01: no seasonal sale within a month, so sale timing stays out
/// of stories that are not about it.
pub const QUIET: UnixSeconds = 1_785_542_400;

pub const SOULS: &[&str] = &["Souls-like", "Dark Fantasy", "Action RPG", "Difficult"];
pub const FARM: &[&str] = &["Farming Sim", "Life Sim", "Relaxing", "Pixel Graphics"];
pub const PUZZLE: &[&str] = &["Puzzle", "Logic", "Minimalist", "Short"];

/// The player every story is about.
pub fn player() -> SteamId {
    test_user()
}

/// The same app with different all-time reviews.
pub fn reviewed(mut app: StoreApp, positive: u32, negative: u32) -> StoreApp {
    app.reviews = Some(ReviewSummary {
        positive,
        negative,
        label: None,
    });
    app
}

/// The same app at a regular price in USD cents and a discount in percent.
pub fn priced(mut app: StoreApp, initial_cents: u64, discount_percent: u8) -> StoreApp {
    app.price = Some(price("USD", initial_cents, discount_percent));
    app
}

/// What the player owns, wants and sees in the store, before the story starts.
#[derive(Default)]
pub struct Script {
    pub owned: Vec<OwnedGame>,
    pub apps: Vec<StoreApp>,
    pub wishlist: Vec<u32>,
    pub featured: FeaturedLists,
    pub lows: Vec<(AppId, PriceHistory)>,
}

impl Script {
    /// A player with an empty public library.
    pub fn newcomer() -> Script {
        Script::default()
    }

    /// A player with four Souls-likes at 75 hours each, last played a
    /// month ago.
    pub fn souls_fan() -> Script {
        let mut script = Script::default();
        for id in 1..=4 {
            script = script.played(store_app_named(id, "Souls", SOULS), 75, 30);
        }
        script
    }

    /// A game played for some hours, last launched some days ago.
    pub fn played(mut self, app: StoreApp, hours: u32, days_ago: i64) -> Self {
        self.owned.push(OwnedGame {
            last_played: Some(QUIET - days_ago * DAY),
            ..owned(app.app_id.0, &app.name, hours * 60)
        });
        self.apps.push(app);
        self
    }

    /// A game the player owns and never launched.
    pub fn backlog(mut self, app: StoreApp) -> Self {
        self.owned.push(owned(app.app_id.0, &app.name, 0));
        self.apps.push(app);
        self
    }

    /// A game on the wishlist, less wanted than those added before it.
    pub fn wish(mut self, app: StoreApp) -> Self {
        self.wishlist.push(app.app_id.0);
        self.apps.push(app);
        self
    }

    /// A game among the store's top sellers.
    pub fn store(mut self, app: StoreApp) -> Self {
        self.featured.top_sellers.push(app.app_id);
        self.apps.push(app);
        self
    }

    /// A game among the store's specials.
    pub fn special(mut self, app: StoreApp) -> Self {
        self.featured.specials.push(app.app_id);
        self.apps.push(app);
        self
    }

    /// A game that exists in the store and nowhere near the player.
    pub fn exists(mut self, app: StoreApp) -> Self {
        self.apps.push(app);
        self
    }

    /// The lowest price the tracker recorded on Steam for a game.
    pub fn low(mut self, app: u32, cents: u64) -> Self {
        let history = PriceHistory {
            steam_low: Some(PricePoint {
                currency: "USD".into(),
                cents,
                discount_percent: 0,
                at: Some(1_700_000_000),
                shop: "Steam".into(),
            }),
            ..PriceHistory::default()
        };
        self.lows.push((AppId(app), history));
        self
    }

    /// The fake Steam holding everything scripted so far.
    pub fn steam(self) -> FakeSteam {
        let steam = FakeSteam::new()
            .with_library(player(), self.owned)
            .with_apps(self.apps)
            .with_wishlist(player(), &self.wishlist)
            .with_featured(self.featured);
        steam.price_history.lock().unwrap().extend(self.lows);
        steam
    }

    /// Starts the story with every port served by the fake Steam.
    pub fn start(self) -> World {
        World::on(Arc::new(self.steam()))
    }
}

/// `store_app` with the id appended to the name, for series of games.
pub fn store_app_named(id: u32, series: &str, tags: &[&str]) -> StoreApp {
    steam_mcp_core::testing::store_app(id, &format!("{series} {id}"), tags)
}

/// A running advisor and handles on everything behind it.
pub struct World {
    pub steam: Arc<FakeSteam>,
    pub memories: Arc<InMemoryMemoryStore<Arc<FixedClock>>>,
    pub clock: Arc<FixedClock>,
    pub advisor: SteamAdvisor,
}

impl World {
    /// Every Steam-facing port served by `steam`, default configuration.
    pub fn on(steam: Arc<FakeSteam>) -> World {
        World::assemble(
            steam.clone(),
            steam.clone(),
            steam.clone(),
            Some(steam),
            AdvisorConfig::default(),
        )
    }

    /// Like [`World::on`] with a different configuration.
    pub fn configured(steam: Arc<FakeSteam>, config: AdvisorConfig) -> World {
        World::assemble(
            steam.clone(),
            steam.clone(),
            steam.clone(),
            Some(steam),
            config,
        )
    }

    /// Full control over the ports, for stories about failing upstreams.
    /// `steam` is only kept as a handle for the test.
    pub fn assemble(
        steam: Arc<FakeSteam>,
        players: Arc<dyn PlayerData>,
        catalog: Arc<dyn Catalog>,
        prices: Option<Arc<dyn PriceHistoryProvider>>,
        config: AdvisorConfig,
    ) -> World {
        let clock = Arc::new(FixedClock::new(QUIET));
        let memories = Arc::new(InMemoryMemoryStore::new(clock.clone()));
        let store: Arc<dyn MemoryStore> = memories.clone();
        let advisor = SteamAdvisor::new(players, catalog, prices, store, clock.clone(), config);
        World {
            steam,
            memories,
            clock,
            advisor,
        }
    }

    pub fn now(&self) -> UnixSeconds {
        Clock::now(&*self.clock)
    }

    /// Saves a memory with a rule and returns its id.
    pub async fn remember(&self, text: &str, rule: Rule) -> MemoryId {
        let memory = NewMemory {
            text: text.to_owned(),
            rule: Some(rule),
            source: MemorySource::Conversation,
            expires_at: None,
        };
        self.advisor
            .remember(player(), memory)
            .await
            .unwrap()
            .memory
            .id
    }

    /// Saves a free-form note and returns its id.
    pub async fn note(&self, text: &str) -> MemoryId {
        let memory = NewMemory {
            text: text.to_owned(),
            rule: None,
            source: MemorySource::Conversation,
            expires_at: None,
        };
        self.advisor
            .remember(player(), memory)
            .await
            .unwrap()
            .memory
            .id
    }

    pub async fn recommend(&self, request: &RecommendRequest) -> RecommendationSet {
        self.advisor
            .recommend(player(), request, &NoProgress)
            .await
            .unwrap()
    }

    /// Buy advice for one game.
    pub async fn advice(&self, app: u32) -> BuyAdvice {
        self.advisor
            .buy_advice(player(), &[AppId(app)])
            .await
            .unwrap()
            .advice
            .remove(0)
    }

    pub async fn taste(&self) -> TasteProfile {
        self.advisor
            .taste_profile(player(), AnalysisDepth::Quick, &NoProgress)
            .await
            .unwrap()
    }

    /// How well a game fits the player's taste, 0..=100.
    pub async fn fit(&self, app: u32) -> u8 {
        let report = self.advisor.game(player(), AppId(app)).await.unwrap();
        report.taste.unwrap().score
    }
}

pub fn names(set: &RecommendationSet) -> Vec<&str> {
    set.items.iter().map(|r| r.game.name.as_str()).collect()
}

/// The factor about one signal; panics with all factors when there is none.
pub fn factor(advice: &BuyAdvice, signal: Signal) -> &Factor {
    advice
        .factors
        .iter()
        .find(|f| f.signal == signal)
        .unwrap_or_else(|| panic!("no {signal:?} factor in {:#?}", advice.factors))
}

/// A request that may show games again, for asking twice in one story.
pub fn again() -> RecommendRequest {
    RecommendRequest {
        allow_repeats: true,
        ..RecommendRequest::default()
    }
}
