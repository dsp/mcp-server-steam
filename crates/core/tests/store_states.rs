//! What the advisor says for each state a store page can be in.
//!
//! A catalog answers for every app in one of four ways: a page, an older
//! copy of a page (the store could not be reached), no page on the store,
//! or "could not be looked up right now". Each must reach the user as
//! what it is. In particular, a page that could not be loaded is unknown:
//! it is never reported as a game that does not exist, and the answer it
//! is missing from never claims to be complete.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use common::{DAY, QUIET, SOULS, Script, World, factor, names, player, priced};
use steam_mcp_core::advisor::{Advisor, AnalysisDepth, NoProgress};
use steam_mcp_core::memory::{GameVerdict, MemorySource, NewMemory, Rule};
use steam_mcp_core::model::Availability;
use steam_mcp_core::output::{
    DealRequest, RecommendRequest, RecommendationSource, Signal, UnansweredReason, Verdict,
};
use steam_mcp_core::testing::{delisted, region_locked, store_app};
use steam_mcp_core::{AppId, Error};

const HOUR: i64 = 3_600;

/// A souls fan, a discounted game that fits, and a clock on the fake.
fn ember_world(script: Script) -> World {
    let world = World::on(Arc::new(script.steam()));
    world.steam.set_now(QUIET);
    world
}

fn ember() -> Script {
    Script::souls_fan()
        .exists(priced(store_app(50, "Ember", SOULS), 3999, 50))
        .exists(priced(store_app(51, "Cinder", SOULS), 3999, 0))
        .low(50, 1999)
}

// ---------------------------------------------------------------------------
// Could not be looked up right now
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_page_that_could_not_be_loaded_is_never_called_not_found() {
    let world = ember_world(ember());
    world.steam.fail_lookups_of(&[50]);
    let advisor = &world.advisor;

    // The game report says the store could not be reached for this app.
    let report = advisor.game(player(), AppId(50)).await;
    match &report {
        Err(Error::Upstream { message, .. }) => assert!(
            message.starts_with("the store page of app 50 could not be loaded right now"),
            "{message}"
        ),
        other => panic!("an outage must be reported as one: {other:?}"),
    }
    assert!(Error::is_transient(report.as_ref().unwrap_err()));

    // Asked about three games, the advice answers for the one it has a
    // page for and says what happened to the other two.
    let asked = [AppId(50), AppId(51), AppId(999)];
    let set = advisor.buy_advice(player(), &asked).await.unwrap();
    assert_eq!(set.advice.len(), 1);
    assert_eq!(set.advice[0].game.app_id, AppId(51));
    let gaps: Vec<(AppId, UnansweredReason)> = set
        .unanswered
        .iter()
        .map(|gap| (gap.app_id, gap.reason))
        .collect();
    assert_eq!(
        gaps,
        [
            (AppId(50), UnansweredReason::NotLoaded),
            (AppId(999), UnansweredReason::NoStorePage),
        ]
    );
    assert!(
        set.unanswered[0]
            .detail
            .contains("could not be loaded right now")
            && set.unanswered[0].detail.contains("try again later"),
        "{}",
        set.unanswered[0].detail
    );
    assert!(set.unanswered[1].detail.contains("no store page"));
    assert!(set.degraded, "an answer with a hole says that it has one");
    assert_eq!(
        set.caveats[..2],
        [
            "1 of the 3 requested games could not be loaded from the store right now and got no advice; that does not mean they do not exist. Try again later.",
            "1 requested game has no store page (removed from the store, or a wrong id) and got no advice.",
        ]
    );
    let counts = set.store_gaps.unwrap();
    assert_eq!((counts.not_loaded, counts.stale), (1, 0));

    // Asked about that game alone, the failure is the outage.
    let alone = advisor.buy_advice(player(), &[AppId(50)]).await;
    assert!(
        matches!(&alone, Err(Error::Upstream { message, .. }) if message.contains("app 50 could not be loaded")),
        "{alone:?}"
    );
    // And feedback on it cannot be filed under the store's name yet,
    // which is not the same as the game not existing.
    let feedback = NewMemory {
        text: "loved it".to_owned(),
        rule: Some(Rule::GameFeedback {
            app_id: AppId(50),
            name: String::new(),
            verdict: GameVerdict::Loved,
        }),
        source: MemorySource::Conversation,
        expires_at: None,
    };
    let saved = advisor.remember(player(), feedback).await;
    assert!(matches!(saved, Err(Error::Upstream { .. })), "{saved:?}");

    // Once the store answers again, so does everything else.
    world.steam.bring_store_up();
    let set = advisor.buy_advice(player(), &asked[..2]).await.unwrap();
    assert_eq!(set.advice.len(), 2);
    assert!(!set.degraded && set.unanswered.is_empty() && set.store_gaps.is_none());
}

#[tokio::test]
async fn an_answer_missing_pages_it_needed_is_partial_and_counts_them() {
    let script = Script::souls_fan()
        .store(store_app(10, "Unreachable", SOULS))
        .store(store_app(11, "Reachable", SOULS));
    let world = ember_world(script);
    world.steam.fail_lookups_of(&[2, 10]);

    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Reachable"]);
    assert!(set.degraded);
    assert!(!set.coverage.complete, "two pages it needed are missing");
    assert_eq!(set.coverage.sampled, None, "nothing was sampled here");
    let counts = set.store_gaps.unwrap();
    assert_eq!((counts.looked_up, counts.not_loaded), (6, 2));
    assert_eq!(
        set.caveats,
        [
            "Store pages could not be loaded right now for 2 of the 6 games this answer looked at (the service did not answer properly); those are unknown here and the answer is based on the rest. Try again later."
        ]
    );

    let profile = world.taste().await;
    assert!(!profile.coverage.complete);
    assert!(profile.degraded, "the profile says that data is missing");
    assert_eq!(profile.coverage.games_with_metadata, 3);
    let counts = profile.store_gaps.unwrap();
    assert_eq!((counts.looked_up, counts.not_loaded), (4, 1));
    assert!(
        profile.caveats[0].starts_with("Store pages could not be loaded right now for 1 of the 4"),
        "{:?}",
        profile.caveats
    );

    // With every page loaded the same calls are complete and say nothing.
    world.steam.bring_store_up();
    let set = world.recommend(&common::again()).await;
    assert!(set.coverage.complete && !set.degraded && set.store_gaps.is_none());
    assert!(set.caveats.is_empty(), "{:?}", set.caveats);
    let profile = world.taste().await;
    assert!(profile.coverage.complete && profile.caveats.is_empty());
    assert!(!profile.degraded && profile.store_gaps.is_none());
}

#[tokio::test]
async fn a_full_analysis_is_complete_and_a_quick_one_is_a_stated_sample() {
    let config = steam_mcp_core::AdvisorConfig {
        quick_analysis_games: 3,
        ..steam_mcp_core::AdvisorConfig::default()
    };
    let script = Script::souls_fan().store(store_app(11, "In The Store", SOULS));
    let world = World::configured(Arc::new(script.steam()), config);

    // Recommendations always use the quick analysis. That it looks at
    // the three most played of four games is a fact about the method:
    // the answer is complete, not degraded, and identical when repeated.
    let first = world.recommend(&common::again()).await;
    let sampled = first.coverage.sampled.clone().unwrap();
    assert_eq!((sampled.analysed, sampled.total), (3, 4));
    assert!((sampled.playtime_share - 0.75).abs() < 1e-9);
    assert!(first.coverage.complete && !first.degraded);
    let second = world.recommend(&common::again()).await;
    assert_eq!(first.coverage, second.coverage);

    let full = world
        .advisor
        .taste_profile(player(), AnalysisDepth::Full, &NoProgress)
        .await
        .unwrap();
    assert!(full.coverage.complete && !full.degraded);
    assert_eq!(full.coverage.sampled, None);
    // A quick profile asked for as such is a sample, and nothing is wrong
    // with it.
    let quick = world.taste().await;
    assert!(quick.coverage.complete && !quick.degraded);
    assert!(quick.coverage.sampled.is_some() && quick.caveats.is_empty());

    // A missing page makes the same quick analysis incomplete, on top
    // of being a sample: the two are independent.
    world.steam.fail_lookups_of(&[1]);
    let quick = world.taste().await;
    assert!(!quick.coverage.complete && quick.degraded);
    assert!(quick.coverage.sampled.is_some());
}

// ---------------------------------------------------------------------------
// No page on the store
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wishlist_entries_without_a_page_are_split_into_gone_and_not_loaded() {
    let mut script = Script::souls_fan()
        .wish(priced(store_app(10, "Still Here", SOULS), 3999, 0))
        .wish(priced(store_app(11, "Unreachable", SOULS), 3999, 50));
    script.wishlist.push(999);
    let world = ember_world(script);
    world.steam.fail_lookups_of(&[11]);

    let view = world.advisor.wishlist(player(), 10).await.unwrap();
    assert_eq!(view.total, 3);
    assert_eq!(view.items.len(), 1);
    assert_eq!(view.items[0].game.name, "Still Here");
    assert_eq!(view.not_on_store, [AppId(999)]);
    assert_eq!(view.not_loaded, [AppId(11)]);
    assert!(view.degraded, "an entry is missing for now");
    assert_eq!(
        view.caveats[1..],
        [
            "1 wishlist entry could not be loaded right now and is not shown; it is still on your wishlist. Try again later.",
            "1 wishlist entry is no longer on the store (removed or delisted) and cannot be shown.",
        ]
    );
    assert!(view.caveats[0].starts_with("Store pages could not be loaded right now for 1 of"));

    // A game that is really gone degrades nothing: that is the answer.
    world.steam.bring_store_up();
    let view = world.advisor.wishlist(player(), 10).await.unwrap();
    assert_eq!(view.items.len(), 2);
    assert!(view.not_loaded.is_empty() && !view.degraded);
    assert_eq!(view.not_on_store, [AppId(999)]);
    assert_eq!(
        view.caveats,
        ["1 wishlist entry is no longer on the store (removed or delisted) and cannot be shown."]
    );
}

// ---------------------------------------------------------------------------
// An older copy of the page
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_older_copy_is_named_with_its_age_and_never_sold_as_current() {
    let world = ember_world(ember());
    assert_eq!(world.advice(50).await.verdict, Verdict::BuyNow);

    // Three hours old: the price is still quoted, as a price from then.
    world.steam.serve_stale(50, QUIET - 3 * HOUR);
    let set = world
        .advisor
        .buy_advice(player(), &[AppId(50)])
        .await
        .unwrap();
    let advice = &set.advice[0];
    assert_eq!(advice.verdict, Verdict::Consider, "{advice:#?}");
    assert_eq!(advice.game.stale_as_of, Some(QUIET - 3 * HOUR));
    assert!(advice.game.price.is_some());
    assert!(
        advice
            .missing
            .iter()
            .any(|m| m.contains("store data from 3 hours ago")),
        "{:?}",
        advice.missing
    );
    assert!(set.degraded);
    assert_eq!(
        set.caveats,
        [
            "Steam could not be reached: 1 game is shown with store data from 3 hours ago; prices may have changed."
        ]
    );
    let counts = set.store_gaps.unwrap();
    assert_eq!(
        (counts.stale, counts.oldest_stale_as_of),
        (1, Some(QUIET - 3 * HOUR))
    );

    // Three days old: the price is no longer quoted at all. The game is
    // then neither free nor unavailable; its price is unknown.
    world.steam.serve_stale(50, QUIET - 3 * DAY);
    let advice = world.advice(50).await;
    assert_eq!(advice.game.price, None);
    assert_eq!(advice.verdict, Verdict::Consider, "{advice:#?}");
    assert!(
        factor(&advice, Signal::Price)
            .detail
            .starts_with("The current price is unknown"),
        "{:#?}",
        advice.factors
    );
    assert!(
        advice
            .missing
            .iter()
            .any(|m| m.starts_with("Current price: unknown")),
        "{:?}",
        advice.missing
    );

    let report = world.advisor.game(player(), AppId(50)).await.unwrap();
    assert_eq!(
        report.caveats[0],
        "Steam could not be reached: this is store data from 3 days ago, and the current price is unknown."
    );
    assert_eq!(report.game.stale_as_of, Some(QUIET - 3 * DAY));
    assert_eq!(report.store_gaps.unwrap().stale, 1);
}

#[tokio::test]
async fn lists_do_not_offer_discounts_they_could_not_confirm() {
    let script = Script::souls_fan()
        .wish(priced(store_app(10, "Was Discounted", SOULS), 3999, 60))
        .wish(priced(store_app(11, "Is Discounted", SOULS), 3999, 50));
    let world = ember_world(script);
    world.steam.serve_stale(10, QUIET - 5 * HOUR);

    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    let listed: Vec<&str> = deals.items.iter().map(|d| d.game.name.as_str()).collect();
    assert_eq!(listed, ["Is Discounted"]);
    assert!(deals.degraded);
    assert!(
        deals.caveats.iter().any(|c| c
            == "1 game that was discounted when last seen is not listed: Steam could not be reached, so its current price is unknown."),
        "{:?}",
        deals.caveats
    );

    let view = world.advisor.wishlist(player(), 10).await.unwrap();
    assert_eq!(view.on_sale, 1);
    assert!(view.degraded);
    let old = view.items.iter().find(|e| e.game.app_id == AppId(10));
    assert_eq!(old.unwrap().game.stale_as_of, Some(QUIET - 5 * HOUR));

    // A recommendation may still name the game; it says what the price
    // is worth, and a request for discounted games leaves it out.
    let set = world.recommend(&common::again()).await;
    let old = set
        .items
        .iter()
        .find(|i| i.game.app_id == AppId(10))
        .unwrap();
    assert_eq!(old.game.stale_as_of, Some(QUIET - 5 * HOUR));
    assert!(
        old.cautions.contains(
            &"Steam could not be reached: the price is from 5 hours ago and may have changed."
                .to_owned()
        ),
        "{:?}",
        old.cautions
    );
    // The discount it could not confirm is not a reason to buy, while the
    // confirmed one is.
    assert!(
        old.reasons.iter().all(|r| !r.contains("% off")),
        "{:?}",
        old.reasons
    );
    let current = set
        .items
        .iter()
        .find(|i| i.game.app_id == AppId(11))
        .unwrap();
    assert!(
        current.reasons.iter().any(|r| r.starts_with("50% off")),
        "{:?}",
        current.reasons
    );
    assert!(
        current.score > old.score,
        "{} / {}",
        current.score,
        old.score
    );
    assert!(set.degraded);
    let on_sale = RecommendRequest {
        on_sale_only: true,
        allow_repeats: true,
        ..RecommendRequest::default()
    };
    assert_eq!(names(&world.recommend(&on_sale).await), ["Is Discounted"]);
}

// ---------------------------------------------------------------------------
// Not sold in the user's country, delisted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_game_not_sold_in_the_users_country_is_said_to_be_exactly_that() {
    let locked = region_locked(priced(store_app(50, "Locked Souls", SOULS), 3999, 60));
    let gone = delisted(priced(store_app(51, "Gone Souls", SOULS), 3999, 60));
    let script = Script::souls_fan()
        .wish(locked)
        .store(gone)
        .store(priced(store_app(52, "Sold Here", SOULS), 3999, 0))
        .low(50, 1599);
    let world = ember_world(script);

    // No purchase verdict, in those words, however good the fit and
    // the discount.
    let advice = world.advice(50).await;
    assert_eq!(advice.verdict, Verdict::NoAdvice);
    assert!(
        factor(&advice, Signal::Price)
            .detail
            .starts_with("Not sold in your country:"),
        "{:#?}",
        advice.factors
    );
    assert_eq!(advice.game.availability, Availability::NotSoldInCountry);
    let advice = world.advice(51).await;
    assert_eq!(advice.verdict, Verdict::NoAdvice);
    assert!(
        factor(&advice, Signal::Price)
            .detail
            .starts_with("No longer sold on Steam:")
    );

    // The report leads with it.
    let report = world.advisor.game(player(), AppId(50)).await.unwrap();
    assert!(
        report.caveats[0].starts_with("Not sold in your country:"),
        "{:?}",
        report.caveats
    );

    // It is not recommended and not a deal: there is nothing to buy.
    let set = world.recommend(&RecommendRequest::default()).await;
    assert_eq!(names(&set), ["Sold Here"]);
    assert_eq!(set.items[0].source, RecommendationSource::Store);
    let deals = world
        .advisor
        .deals(player(), &DealRequest::default())
        .await
        .unwrap();
    assert!(deals.items.is_empty(), "{:#?}", deals.items);

    // On the wishlist it is shown as what it is. Nothing is degraded:
    // the store answered.
    let view = world.advisor.wishlist(player(), 10).await.unwrap();
    assert_eq!(view.items.len(), 1);
    assert_eq!(
        view.items[0].game.availability,
        Availability::NotSoldInCountry
    );
    assert_eq!(view.on_sale, 0);
    assert!(!view.degraded && view.not_on_store.is_empty() && view.not_loaded.is_empty());
}
