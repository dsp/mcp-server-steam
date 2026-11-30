//! Product requirements, told as stories about one player and run
//! through the real advisor on fake ports.
#![allow(clippy::unwrap_used)]

mod common;

use common::{
    DAY, FARM, PUZZLE, SOULS, Script, again, factor, names, player, priced, reviewed,
    store_app_named,
};
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress};
use steam_mcp_core::memory::{
    GameVerdict, MemoryFilter, MemorySource, NewMemory, PlatformRequirement, Rule, Sentiment,
};
use steam_mcp_core::output::{
    Confidence, DealRequest, Direction, LibraryQuery, RecommendRequest, RecommendationSource,
    Signal, TasteProfile, Verdict,
};
use steam_mcp_core::testing::store_app;
use steam_mcp_core::{AppId, Error};

fn taste(subject: &str, sentiment: Sentiment) -> Rule {
    Rule::Taste {
        subject: subject.to_owned(),
        sentiment,
    }
}

fn feedback(app: u32, verdict: GameVerdict) -> Rule {
    Rule::GameFeedback {
        app_id: AppId(app),
        name: "whatever the model called it".to_owned(),
        verdict,
    }
}

fn budget(cents: u64) -> Rule {
    Rule::Budget {
        max_price_cents: cents,
        currency: "USD".to_owned(),
    }
}

/// The affinity the profile reports for a trait, liked or disliked.
fn affinity(profile: &TasteProfile, name: &str) -> Option<f64> {
    profile
        .likes
        .iter()
        .chain(&profile.dislikes)
        .find(|a| a.name == name)
        .map(|a| a.score)
}

// ---------------------------------------------------------------------------
// What to play next
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_souls_fan_gets_the_unplayed_souls_like_before_a_better_rated_farming_sim() {
    let world = Script::souls_fan()
        .backlog(store_app(10, "Unplayed Souls", SOULS))
        .backlog(reviewed(store_app(11, "Cosy Farm", FARM), 49_000, 1_000))
        .start();

    let set = world.recommend(&RecommendRequest::default()).await;

    assert_eq!(names(&set), ["Unplayed Souls", "Cosy Farm"]);
    let (souls, farm) = (&set.items[0], &set.items[1]);
    assert!(
        souls.score > farm.score + 10,
        "{} vs {}",
        souls.score,
        farm.score
    );
    assert_eq!(souls.source, RecommendationSource::Backlog);
    assert!(souls.game.owned.is_some(), "it is already in the library");
    // The explanation names facts the player can check.
    assert!(souls.reasons.iter().any(|r| r.contains("Souls-like")));
    assert_eq!(souls.similar_played[0].playtime_hours, 75.0);
    assert_eq!(souls.similar_played[0].shared_traits[0], "Souls-like");
    assert!(set.coverage.complete);
    assert_eq!(set.coverage.played_games, 4);
}

#[tokio::test]
async fn avoiding_horror_removes_the_top_pick_and_names_the_memory() {
    let horror = &["Souls-like", "Horror", "Dark Fantasy", "Action RPG"];
    let world = Script::souls_fan()
        .store(store_app(10, "Dread Souls", horror))
        .store(store_app(11, "Cosy Farm", FARM))
        .start();
    let before = world.recommend(&again()).await;
    assert_eq!(before.items[0].game.name, "Dread Souls");
    assert!(before.excluded.is_empty());

    let memory = world
        .remember("I can't stand horror", taste("horror", Sentiment::Avoid))
        .await;
    let after = world.recommend(&again()).await;

    assert_eq!(names(&after), ["Cosy Farm"]);
    assert_eq!(after.excluded.len(), 1);
    let excluded = &after.excluded[0];
    assert_eq!(
        (excluded.app_id, excluded.name.as_str()),
        (AppId(10), "Dread Souls")
    );
    assert_eq!(excluded.memory_id.as_ref(), Some(&memory));
    assert!(excluded.reason.contains("Horror"), "{}", excluded.reason);

    // Asked directly, the advisor gives the same answer for the same reason.
    let advice = world.advice(10).await;
    assert_eq!(advice.verdict, Verdict::Skip);
    assert_eq!(advice.confidence, Confidence::High);
    let decisive = factor(&advice, Signal::Memory);
    assert_eq!(
        (decisive.weight, decisive.direction),
        (3, Direction::Against)
    );
    assert_eq!(decisive.memory_id.as_ref(), Some(&memory));
}

#[tokio::test]
async fn asking_twice_does_not_repeat_the_first_list() {
    let mut script = Script::souls_fan();
    for id in 10..16 {
        script = script.store(store_app_named(id, "Store Souls", SOULS));
    }
    let world = script.start();
    let request = RecommendRequest {
        limit: 3,
        ..RecommendRequest::default()
    };

    let first = world.recommend(&request).await;
    let second = world.recommend(&request).await;

    assert_eq!((first.items.len(), second.items.len()), (3, 3));
    for shown in names(&first) {
        assert!(!names(&second).contains(&shown), "{shown} was repeated");
    }
    assert!(
        second
            .caveats
            .iter()
            .any(|c| c.starts_with("3 games were left out for having been recommended")),
        "{:?}",
        second.caveats
    );

    // Everything has been shown now, and the answer says so instead of
    // quietly starting over.
    let third = world.recommend(&request).await;
    assert!(third.items.is_empty());
    assert!(
        third
            .caveats
            .iter()
            .any(|c| c.starts_with("6 games were left out"))
    );

    // The caller can ask for repeats, and after three weeks they return anyway.
    let repeats = world
        .recommend(&RecommendRequest {
            allow_repeats: true,
            ..request.clone()
        })
        .await;
    assert_eq!(names(&repeats), names(&first));
    world.clock.advance(22 * DAY);
    assert_eq!(world.recommend(&request).await.items.len(), 3);
}

#[tokio::test]
async fn ninety_five_percent_of_forty_reviews_ranks_below_ninety_two_percent_of_eighty_thousand() {
    let tiny = || reviewed(store_app(10, "Tiny Sample", SOULS), 38, 2);
    let big = || reviewed(store_app(11, "Big Sample", SOULS), 73_600, 6_400);

    // For a player whose taste both games fit equally...
    let fan = Script::souls_fan().store(tiny()).store(big()).start();
    let set = fan.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Big Sample", "Tiny Sample"]);
    assert_eq!(set.items[1].game.review_percent, Some(95));
    assert!(
        set.items[1]
            .cautions
            .iter()
            .any(|c| c.contains("Only 40 user reviews")),
        "{:?}",
        set.items[1].cautions
    );

    // ...and for someone we know nothing about.
    let newcomer = Script::newcomer().store(tiny()).store(big()).start();
    let set = newcomer.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Big Sample", "Tiny Sample"]);
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("too small to infer taste"))
    );
}

#[tokio::test]
async fn every_source_is_represented_and_the_mood_of_the_moment_counts() {
    let world = Script::souls_fan()
        .backlog(store_app(10, "Backlog Souls", SOULS))
        .wish(store_app(11, "Wished Farm", FARM))
        .store(store_app(12, "Store Souls", SOULS))
        .store(store_app(13, "Brain Teaser", PUZZLE))
        .start();

    let set = world.recommend(&again()).await;
    let source_of = |name: &str| {
        set.items
            .iter()
            .find(|r| r.game.name == name)
            .unwrap()
            .source
    };
    assert_eq!(source_of("Backlog Souls"), RecommendationSource::Backlog);
    assert_eq!(source_of("Wished Farm"), RecommendationSource::Wishlist);
    assert_eq!(source_of("Store Souls"), RecommendationSource::Store);
    assert_ne!(set.items[0].game.name, "Brain Teaser");

    let in_the_mood = RecommendRequest {
        include_traits: vec!["puzzle".to_owned()],
        ..again()
    };
    let set = world.recommend(&in_the_mood).await;
    assert_eq!(set.items[0].game.name, "Brain Teaser");
    assert_eq!(set.items[0].reasons[0], "Has the requested traits: Puzzle.");

    let only_wishlist = RecommendRequest {
        sources: vec![RecommendationSource::Wishlist],
        ..again()
    };
    assert_eq!(
        names(&world.recommend(&only_wishlist).await),
        ["Wished Farm"]
    );
}

#[tokio::test]
async fn games_like_a_named_one_come_from_the_known_pool_and_the_answer_says_so() {
    let world = Script::souls_fan()
        .exists(store_app(
            99,
            "Loop Hero",
            &["Roguelike", "Deckbuilder", "Strategy"],
        ))
        .store(store_app(10, "Souls Again", SOULS))
        .store(store_app(
            11,
            "Card Run",
            &["Roguelike", "Deckbuilder", "Card Game"],
        ))
        .start();

    let request = RecommendRequest {
        similar_to: vec![AppId(99)],
        ..RecommendRequest::default()
    };
    let set = world.recommend(&request).await;

    assert_eq!(set.items[0].game.name, "Card Run");
    assert_eq!(set.items[0].source, RecommendationSource::Similar);
    assert!(set.items[0].reasons[0].starts_with("Similar to Loop Hero: shares "));
    assert!(!names(&set).contains(&"Loop Hero"));
    assert!(set.caveats.iter().any(|c| c.contains("no similarity API")));
}

// ---------------------------------------------------------------------------
// Should I buy this?
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_budget_turns_buy_now_into_wait_for_sale() {
    let world = Script::souls_fan()
        .store(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .start();
    let before = world.advice(50).await;
    assert_eq!(before.verdict, Verdict::BuyNow);

    let memory = world
        .remember("Never more than 15 dollars for a game", budget(1500))
        .await;
    let after = world.advice(50).await;

    assert_eq!(after.verdict, Verdict::WaitForSale);
    let decisive = factor(&after, Signal::Memory);
    assert_eq!(decisive.memory_id.as_ref(), Some(&memory));
    assert_eq!(decisive.weight, 3);
    assert_eq!(
        decisive.detail,
        "Costs 19.99 USD, above your budget of 15.00 USD. Wait for 15.00 USD or less."
    );
    // The taste fit is still reported: the game is wanted, just not at this price.
    assert_eq!(factor(&after, Signal::TasteMatch).direction, Direction::For);

    // The same rule keeps the game out of recommendations, visibly.
    let set = world.recommend(&again()).await;
    assert!(set.items.is_empty());
    assert_eq!(set.excluded[0].memory_id.as_ref(), Some(&memory));
    assert!(set.excluded[0].reason.contains("19.99 USD"));
}

#[tokio::test]
async fn a_budget_does_not_hide_games_the_player_already_owns() {
    let world = Script::souls_fan()
        .backlog(priced(store_app(10, "Owned Epic", SOULS), 5999, 0))
        .start();
    world.remember("Max 15 dollars", budget(1500)).await;

    let set = world.recommend(&RecommendRequest::default()).await;

    assert_eq!(names(&set), ["Owned Epic"], "playing it costs nothing");
    assert_eq!(world.advice(10).await.verdict, Verdict::AlreadyOwned);
}

#[tokio::test]
async fn a_good_fit_at_its_lowest_price_is_a_confident_buy() {
    let world = Script::souls_fan()
        .exists(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .low(50, 1999)
        .start();

    let advice = world.advice(50).await;

    assert_eq!(advice.verdict, Verdict::BuyNow);
    assert_eq!(advice.confidence, Confidence::High);
    let history = factor(&advice, Signal::PriceHistory);
    assert_eq!((history.direction, history.weight), (Direction::For, 3));
    assert!(
        history.detail.contains("lowest recorded price"),
        "{}",
        history.detail
    );
    assert!(advice.missing.is_empty(), "{:?}", advice.missing);
    let taste = advice.taste.unwrap();
    assert!(taste.score >= 80);
    assert_eq!(taste.similar_played[0].name, "Souls 1");
}

#[tokio::test]
async fn full_price_shortly_before_a_seasonal_sale_means_wait() {
    let world = Script::souls_fan()
        .exists(priced(store_app(50, "Ember", SOULS), 3999, 0))
        .start();
    assert_eq!(
        world.advice(50).await.verdict,
        Verdict::BuyNow,
        "no sale in sight"
    );

    // 2026-11-29, eighteen days before the estimated Winter Sale.
    world.clock.set(1_795_910_400);
    let advice = world.advice(50).await;

    assert_eq!(advice.verdict, Verdict::WaitForSale);
    let timing = factor(&advice, Signal::SaleTiming);
    assert!(timing.detail.contains("Steam Winter Sale"));
    assert!(timing.detail.contains("estimated"), "never stated as fact");
    let sale = advice.next_major_sale.unwrap();
    assert!(sale.is_estimate);
    assert_eq!(
        (sale.estimated_start.as_str(), sale.days_until),
        ("2026-12-17", 18)
    );
}

#[tokio::test]
async fn owned_free_and_unreleased_games_get_a_decisive_answer() {
    let mut free = store_app(51, "Free Souls", SOULS);
    free.is_free = true;
    free.price = None;
    let mut unreleased = store_app(52, "Souls Next Year", SOULS);
    unreleased.release.coming_soon = true;
    unreleased.price = None;
    let world = Script::souls_fan().exists(free).exists(unreleased).start();

    let advice = world
        .advisor
        .buy_advice(player(), &[AppId(1), AppId(51), AppId(52)])
        .await
        .unwrap()
        .advice;

    let verdicts: Vec<Verdict> = advice.iter().map(|a| a.verdict).collect();
    assert_eq!(
        verdicts,
        [Verdict::AlreadyOwned, Verdict::Free, Verdict::NotReleased],
        "in the order asked"
    );
    assert!(advice.iter().all(|a| a.confidence == Confidence::High));
}

#[tokio::test]
async fn a_private_library_still_gets_review_and_price_based_advice() {
    let world = Script::souls_fan()
        .exists(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .low(50, 1999)
        .start();
    world.steam.make_private(player());

    let advice = world.advice(50).await;

    // Good reviews at a record low are a reason to look, not a reason to
    // buy: "buy now" needs evidence that this player will like the game,
    // and nothing is known about the player. (This used to be BuyNow.)
    assert_eq!(advice.verdict, Verdict::Consider);
    assert_eq!(
        advice.confidence,
        Confidence::Low,
        "nothing is known about the player"
    );
    assert!(advice.taste.is_none());
    assert!(
        advice
            .factors
            .iter()
            .all(|f| f.signal != Signal::TasteMatch)
    );
    assert_eq!(factor(&advice, Signal::Reviews).direction, Direction::For);
    assert_eq!(
        factor(&advice, Signal::PriceHistory).direction,
        Direction::For
    );
    assert_eq!(
        advice.missing,
        [
            "Ownership could not be checked: your Steam library is private, so you may already own this game.",
            "Play history: your Steam library is private, so the taste fit could not be judged."
        ]
    );
}

#[tokio::test]
async fn a_private_library_breaks_nothing_that_can_work_without_it() {
    let world = Script::souls_fan()
        .store(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .start();
    world.steam.make_private(player());
    let advisor = &world.advisor;

    let profile = advisor.profile(player()).await.unwrap();
    assert!(profile.library_private);
    assert!(profile.library.is_none() && profile.top_games.is_empty());
    assert_eq!(profile.player.persona_name, "tester");

    let hits = advisor.search_games(player(), "ember", 5).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].owned.is_none());

    let report = advisor.game(player(), AppId(50)).await.unwrap();
    assert_eq!(report.game.name, "Ember");
    assert!(report.taste.is_none());
    assert!(
        report
            .caveats
            .iter()
            .any(|c| c.contains("library is private"))
    );

    // Memories are the player's own and never depend on Steam's privacy settings.
    let memory = world
        .remember("I love Souls-likes", taste("Souls-like", Sentiment::Love))
        .await;
    assert_eq!(advisor.profile(player()).await.unwrap().memory_count, 1);
    let listed = advisor
        .memories(player(), &MemoryFilter::default())
        .await
        .unwrap();
    assert_eq!(listed[0].id, memory);

    // Recommendations fall back to the store, steered by that memory.
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Ember"]);
    assert_eq!(set.items[0].memory_ids, std::slice::from_ref(&memory));
    assert!(set.caveats.iter().any(|c| c.contains("library is private")));
    assert!(
        set.caveats
            .iter()
            .any(|c| c.contains("wishlist is private"))
    );

    let wishlist = advisor.wishlist(player(), 10).await.unwrap();
    assert!(wishlist.items.is_empty());
    assert!(wishlist.caveats[0].contains("wishlist is private"));

    // Only what is about the library itself fails, and says why.
    let listing = advisor.library(player(), &LibraryQuery::default()).await;
    assert!(matches!(listing, Err(Error::PrivateProfile)));
    let profile = advisor
        .taste_profile(player(), AnalysisDepth::Quick, &NoProgress)
        .await;
    assert!(matches!(profile, Err(Error::PrivateProfile)));

    assert!(advisor.forget(player(), &memory).await.unwrap().is_some());
}

// ---------------------------------------------------------------------------
// Taste and memories
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_loved_three_hour_game_shifts_the_profile() {
    let walking = &["Walking Simulator", "Narrative"];
    let world = Script::souls_fan()
        .played(store_app(9, "Brief", walking), 3, 5)
        .exists(store_app(60, "Stroll", walking))
        .start();
    let before = world.taste().await;
    let fit_before = world.fit(60).await;
    let weak = affinity(&before, "Walking Simulator").unwrap_or(0.0);

    let memory = world
        .remember(
            "Brief was short, but I adored it",
            feedback(9, GameVerdict::Loved),
        )
        .await;
    let after = world.taste().await;

    let strong = affinity(&after, "Walking Simulator").unwrap();
    assert!(strong > 2.0 * weak && strong > 0.25, "{weak} -> {strong}");
    assert!(after.memories_applied.contains(&memory));
    assert!(world.fit(60).await > fit_before + 10);
    // Three hours of play did not suddenly outweigh 300 hours of Souls-likes.
    assert_eq!(after.likes[0].name, "Souls-like");
}

#[tokio::test]
async fn a_disliked_game_does_not_poison_traits_it_shares_with_a_200_hour_favourite() {
    let world = Script::newcomer()
        .played(
            store_app(1, "Favourite", &["Open World", "RPG", "Fantasy"]),
            200,
            10,
        )
        .played(
            store_app(2, "Letdown", &["Open World", "RPG", "Survival Crafting"]),
            6,
            10,
        )
        .played(
            store_app(3, "Second", &["Open World", "RPG", "Story Rich"]),
            40,
            60,
        )
        .played(
            store_app(4, "Third", &["Fantasy", "RPG", "Turn-Based"]),
            30,
            90,
        )
        .exists(store_app(
            60,
            "Open Realm",
            &["Open World", "RPG", "Fantasy"],
        ))
        .exists(store_app(
            61,
            "Scrap",
            &["Survival Crafting", "Base Building"],
        ))
        .start();
    let before = world.taste().await;
    let fit_before = world.fit(60).await;

    let memory = world
        .remember("Letdown was a chore", feedback(2, GameVerdict::Disliked))
        .await;
    let after = world.taste().await;

    for shared in ["Open World", "RPG"] {
        let (was, is) = (
            affinity(&before, shared).unwrap(),
            affinity(&after, shared).unwrap(),
        );
        assert!(is > 0.0 && was - is < 0.1, "{shared}: {was} -> {is}");
    }
    assert!(
        world.fit(60).await + 5 >= fit_before,
        "a game like the favourite still fits"
    );

    let distinctive = after
        .dislikes
        .iter()
        .find(|d| d.name == "Survival Crafting")
        .unwrap();
    assert!(distinctive.score < 0.0);
    assert_eq!(distinctive.memory_id.as_ref(), Some(&memory));
    assert!(
        world.fit(61).await < 50,
        "what set the letdown apart now counts against a game"
    );
}

#[tokio::test]
async fn what_the_player_says_outweighs_what_they_played() {
    let world = Script::souls_fan()
        .store(store_app(10, "More Souls", SOULS))
        .store(store_app(11, "Cosy Farm", FARM))
        .start();
    assert_eq!(
        world.recommend(&again()).await.items[0].game.name,
        "More Souls"
    );

    let burnt_out = world
        .remember(
            "I'm burnt out on Souls-likes",
            taste("souls like", Sentiment::Dislike),
        )
        .await;
    let cosy = world
        .remember("I want something cosy", taste("Relaxing", Sentiment::Love))
        .await;
    let set = world.recommend(&again()).await;

    assert_eq!(
        names(&set),
        ["Cosy Farm", "More Souls"],
        "disliked is demoted, not removed"
    );
    assert_eq!(set.items[0].memory_ids, [cosy]);
    assert_eq!(set.items[1].memory_ids, std::slice::from_ref(&burnt_out));

    // Saying the opposite later replaces the earlier statement.
    let saved = world
        .advisor
        .remember(
            player(),
            NewMemory {
                text: "Actually, Souls-likes are great again".to_owned(),
                rule: Some(taste("Souls-like", Sentiment::Love)),
                source: MemorySource::Conversation,
                expires_at: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.replaced.map(|m| m.id), Some(burnt_out));
    assert_eq!(
        world.recommend(&again()).await.items[0].game.name,
        "More Souls"
    );
}

#[tokio::test]
async fn not_interested_hides_one_game_and_says_nothing_about_its_kind() {
    let world = Script::souls_fan()
        .store(store_app(10, "Souls A", SOULS))
        .store(store_app(11, "Souls B", SOULS))
        .start();

    let memory = world
        .remember("Not for me", feedback(10, GameVerdict::NotInterested))
        .await;
    let set = world.recommend(&RecommendRequest::default()).await;

    assert_eq!(names(&set), ["Souls B"]);
    assert_eq!(set.excluded[0].memory_id.as_ref(), Some(&memory));
    assert!(set.items[0].score >= 80, "its twin is still a strong pick");
}

#[tokio::test]
async fn a_temporary_rule_stops_applying_when_it_expires() {
    let mut verified = store_app(10, "Deck Souls", SOULS);
    verified.deck = Some(steam_mcp_core::model::DeckCompat::Verified);
    // Valve rated this one as not working on the Deck. (A game without a
    // rating used to be excluded here as well; a missing fact no longer
    // decides anything, see `an_unrated_game_is_not_ruled_out_by_a_deck_rule`.)
    let mut desktop = store_app(11, "Desktop Souls", SOULS);
    desktop.deck = Some(steam_mcp_core::model::DeckCompat::Unsupported);
    let world = Script::souls_fan().store(verified).store(desktop).start();
    let saved = world
        .advisor
        .remember(
            player(),
            NewMemory {
                text: "I only have my Steam Deck this month".to_owned(),
                rule: Some(Rule::Platform {
                    require: PlatformRequirement::DeckVerified,
                }),
                source: MemorySource::Conversation,
                expires_at: Some(world.now() + 30 * DAY),
            },
        )
        .await
        .unwrap();

    let travelling = world.recommend(&again()).await;
    assert_eq!(names(&travelling), ["Deck Souls"]);
    assert_eq!(travelling.excluded[0].name, "Desktop Souls");
    assert_eq!(travelling.excluded[0].memory_id, Some(saved.memory.id));
    assert!(
        travelling.excluded[0].reason.contains("Unsupported"),
        "{}",
        travelling.excluded[0].reason
    );

    world.clock.advance(31 * DAY);
    let home = world.recommend(&again()).await;
    assert_eq!(home.items.len(), 2);
    assert!(home.excluded.is_empty());
}

#[tokio::test]
async fn notes_are_handed_back_rather_than_silently_dropped() {
    let world = Script::souls_fan()
        .store(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .start();
    let note = world
        .note("I mostly play on the train, in short sessions")
        .await;

    let set = world.recommend(&again()).await;
    assert_eq!(set.notes.len(), 1);
    assert_eq!(set.notes[0].id, note);
    assert_eq!(world.advice(50).await.notes[0].id, note);
    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert_eq!(deals.notes[0].id, note);
    // A note cannot change the ranking, so it is not claimed as an influence.
    assert!(set.items[0].memory_ids.is_empty());
}

// ---------------------------------------------------------------------------
// Deals and the wishlist
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deals_put_what_fits_the_player_before_the_deepest_discount() {
    let world = Script::souls_fan()
        .wish(priced(store_app(10, "Wished Souls", SOULS), 3999, 50))
        .special(priced(store_app(11, "Cheap Farm", FARM), 1999, 85))
        .special(priced(store_app(12, "Full Price Souls", SOULS), 3999, 0))
        .low(10, 1999)
        .start();

    let set = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();

    let listed: Vec<&str> = set.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(
        listed,
        ["Wished Souls", "Cheap Farm"],
        "only discounted games are deals"
    );
    let best = &set.items[0];
    assert!(best.at_historic_low);
    assert!(best.game.on_wishlist);
    assert!(best.taste_score.unwrap() >= 80);
    assert!(best.deal_score > set.items[1].deal_score);

    // A minimum-discount rule applies here as everywhere else.
    world
        .remember("Only at 75% off or more", Rule::MinDiscount { percent: 75 })
        .await;
    let set = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    let listed: Vec<&str> = set.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(listed, ["Cheap Farm"]);
    assert!(
        !set.caveats.is_empty(),
        "the answer says a deal was ruled out"
    );
}

#[tokio::test]
async fn the_wishlist_shows_discounts_first_and_how_well_each_game_fits() {
    let world = Script::souls_fan()
        .wish(store_app(10, "Most Wanted", SOULS))
        .wish(priced(store_app(11, "On Sale", FARM), 1999, 40))
        .start();

    let view = world.advisor.wishlist(player(), 10).await.unwrap();

    let listed: Vec<&str> = view.items.iter().map(|e| e.game.name.as_str()).collect();
    assert_eq!(listed, ["On Sale", "Most Wanted"]);
    assert_eq!((view.total, view.on_sale), (2, 1));
    assert_eq!(view.items[1].priority, 1);
    assert!(view.items[1].taste_score.unwrap() > view.items[0].taste_score.unwrap());
    assert!(view.caveats.is_empty(), "{:?}", view.caveats);
}

// ---------------------------------------------------------------------------
// Determinism
// ---------------------------------------------------------------------------

/// Every answer the advisor gives in one fresh world, as JSON.
async fn transcript() -> Vec<String> {
    let mut script = Script::souls_fan()
        .backlog(store_app(10, "Backlog Souls", SOULS))
        .backlog(store_app(11, "Backlog Farm", FARM))
        .wish(priced(store_app(12, "Wished Souls", SOULS), 3999, 50))
        .wish(store_app(13, "Wished Puzzle", PUZZLE))
        .special(priced(store_app(14, "Special Farm", FARM), 1999, 75))
        .low(12, 1999);
    // Twins in everything but id and name, to exercise the tie-breaks.
    for id in 20..30 {
        script = script.store(store_app_named(id, "Twin", SOULS));
    }
    let world = script.start();
    world
        .remember("No horror", taste("horror", Sentiment::Avoid))
        .await;
    world.remember("Max 30 dollars", budget(3000)).await;
    world.note("Short sessions only").await;
    let advisor = &world.advisor;
    let apps = [AppId(12), AppId(13), AppId(14), AppId(20)];

    let json = |value: serde_json::Value| value.to_string();
    vec![
        json(serde_json::to_value(advisor.profile(player()).await.unwrap()).unwrap()),
        json(serde_json::to_value(world.taste().await).unwrap()),
        json(serde_json::to_value(world.recommend(&RecommendRequest::default()).await).unwrap()),
        json(serde_json::to_value(advisor.buy_advice(player(), &apps).await.unwrap()).unwrap()),
        json(
            serde_json::to_value(
                advisor
                    .deals(player(), &DealRequest::default())
                    .await
                    .unwrap(),
            )
            .unwrap(),
        ),
        json(serde_json::to_value(advisor.wishlist(player(), 10).await.unwrap()).unwrap()),
    ]
}

#[tokio::test]
async fn the_same_world_always_gets_the_same_answers() {
    let first = transcript().await;
    for _ in 0..3 {
        assert_eq!(transcript().await, first);
    }
}
