//! Current deals and the wishlist view.
//!
//! # Deal score
//!
//! A deal is a discounted game the user does not own. Its score is a
//! weighted mean, times 100:
//!
//! | Component      | Weight | Applies when                  |
//! |----------------|--------|-------------------------------|
//! | discount depth | 0.40   | always (full at 75% off)      |
//! | taste fit      | 0.35   | the taste model is usable     |
//! | review quality | 0.25   | always                        |
//! | popularity     | 0.15   | the taste model is not usable |
//!
//! plus 10 points when price history shows the current price matches or
//! beats the lowest recorded price. A deep discount on a game that does
//! not fit, or that players dislike, is therefore not a good deal *for
//! this user*.
//!
//! The score is not capped at 100 for ranking, so that two excellent
//! deals at a historic low are still told apart; only the displayed
//! number is.
//!
//! Memories apply as everywhere: hard blocks and broken rules remove a
//! deal, and the strongest removed deals are reported with the memory
//! responsible. A rule that could not be checked (no Steam Deck rating,
//! no reviews) never removes a deal: it costs five points and is stated
//! as a caution on the entry.
//!
//! # Wishlist view
//!
//! The wishlist is the user's own list, so nothing is hidden from it.
//! Entries a memory speaks against are flagged with the reason and the
//! memory, and listed after all others. Entries without a store page are
//! reported as what they are: no longer on the store, or not loaded right
//! now.
//!
//! # Older copies of store pages
//!
//! While the store cannot be reached, pages may be older copies. A deal
//! is a claim about the price now, so no deal is listed from such a page
//! and a wishlist entry on one is not counted as on sale; its card says
//! how old the data is.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::constraints::{Constraints, Evaluation};
use crate::ids::AppId;
use crate::memory::{Memory, MemoryId};
use crate::model::{
    AppKind, FeaturedLists, OwnedGame, Price, PriceHistory, StoreApp, UnixSeconds, WishlistItem,
};
use crate::output::{
    Deal, DealRequest, DealSet, Exclusion, GameCard, Ownership, WishlistEntry, WishlistView,
};
use crate::ports::StalePages;
use crate::quality::{popularity, quality};
use crate::recommend::{
    MAX_EXCLUSIONS, applied_memories, deal_depth, discount_sentence, notes, review_share,
};
use crate::taste::{FitScore, NO_TASTE, TasteModel};
use crate::text::{self, count, percent};

/// Most deals or wishlist entries one call returns.
pub const MAX_DEALS: usize = 50;
pub const MAX_WISHLIST_ENTRIES: usize = 200;

/// The discount is what makes a deal a deal, so it leads, but fit and
/// quality together outweigh it: 90% off a game the user would not enjoy
/// is not worth their attention.
const W_DEPTH: f64 = 0.40;
const W_FIT: f64 = 0.35;
const W_QUALITY: f64 = 0.25;

/// Stand-in for the fit when the taste model is unusable: widely played
/// games are the safer suggestion for someone we know nothing about.
const W_POPULARITY: f64 = 0.15;

/// Points added at the lowest recorded price: the one fact that says the
/// discount is as good as it has ever been.
const HISTORIC_LOW_BONUS: f64 = 10.0;

/// Points a deal loses when a saved rule could not be checked for it, so
/// that an equal deal that verifiably satisfies the rule ranks first.
const UNVERIFIED_PENALTY: f64 = 5.0;

/// Taste fit from which the fit is quoted as a reason for a deal.
const NOTABLE_FIT: u8 = 60;

/// Review share from which reviews are quoted as a reason, with at least
/// this many reviews behind it.
const NOTABLE_REVIEWS: f64 = 0.80;
const MIN_REVIEWS: u32 = 50;

/// Everything the deal ranking needs, fetched beforehand.
#[derive(Debug, Clone)]
pub struct DealInput<'a> {
    pub owned: &'a [OwnedGame],
    pub wishlist: &'a [WishlistItem],
    pub featured: &'a FeaturedLists,
    /// Store data of wishlist and featured games.
    pub apps: &'a [StoreApp],
    pub taste: &'a TasteModel,
    pub memories: &'a [Memory],
    /// Price history of whichever deals it was fetched for; may be empty.
    pub price_history: &'a BTreeMap<AppId, PriceHistory>,
    pub request: &'a DealRequest,
    pub now: UnixSeconds,
    /// Which of `apps` are older copies of their store page, served
    /// because the store could not be reached. A deal is a claim about
    /// the price right now, so none is made from such a page.
    pub stale: &'a StalePages,
}

/// A discounted game that passed every filter.
struct Offer<'a> {
    app: &'a StoreApp,
    price: &'a Price,
    fit: FitScore,
    rules: Evaluation,
    on_wishlist: bool,
    at_historic_low: bool,
    /// Not capped at 100, so the best deals are still ordered.
    score: f64,
}

/// What screening the pool produced.
struct Screened<'a> {
    /// Deals that passed, best first.
    offers: Vec<Offer<'a>>,
    /// Deals a memory removed, with the score they would have had.
    excluded: Vec<(f64, Exclusion)>,
    caveats: Vec<String>,
}

/// Why a memory speaks against an app, with the memory: a block from the
/// taste model first, then the first broken rule.
fn objection(fit: &FitScore, rules: &Evaluation) -> Option<(String, MemoryId)> {
    if let Some(block) = &fit.blocked {
        return Some((block.reason.clone(), block.memory_id.clone()));
    }
    rules
        .violations
        .first()
        .map(|violation| (violation.reason.clone(), violation.memory_id.clone()))
}

/// True when the current price matches or beats the recorded low it is
/// judged against: the one buy advice uses, [`PriceHistory::reference_low`].
pub fn at_historic_low(price: &Price, history: &PriceHistory) -> bool {
    history
        .reference_low(price)
        .is_some_and(|low| price.final_cents <= low.cents)
}

/// Ranks current discounts for the user.
pub fn deals(input: &DealInput<'_>) -> DealSet {
    let Screened {
        offers,
        mut excluded,
        mut caveats,
    } = offers(input);
    let limit = input.request.limit.clamp(1, MAX_DEALS);
    if !input.taste.is_usable() {
        caveats.push(format!(
            "{NO_TASTE}; deals are ranked by discount, review quality and popularity."
        ));
    } else if input.taste.is_narrow() {
        caveats.push(
            "Nearly all of your play time is in one or two games, so the taste profile is narrow."
                .to_owned(),
        );
    }
    // The removed deals worth mentioning: those that would have been
    // shown, strongest first.
    let cutoff = if offers.len() < limit {
        f64::NEG_INFINITY
    } else {
        offers[limit - 1].score
    };
    excluded.retain(|(score, _)| *score >= cutoff);
    excluded.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.name.cmp(&b.1.name))
            .then_with(|| a.1.app_id.cmp(&b.1.app_id))
    });
    DealSet {
        items: offers
            .iter()
            .take(limit)
            .map(|offer| explain(offer, input))
            .collect(),
        excluded: excluded
            .into_iter()
            .take(MAX_EXCLUSIONS)
            .map(|(_, exclusion)| exclusion)
            .collect(),
        notes: notes(input.memories, input.now),
        degraded: false,
        store_gaps: None,
        caveats,
    }
}

/// The apps whose price history is worth fetching: the `count` best
/// deals as ranked without history. Looking up every discounted game
/// would cost one tracker request each.
pub fn history_candidates(input: &DealInput<'_>, count: usize) -> Vec<AppId> {
    offers(input)
        .offers
        .iter()
        .take(count)
        .map(|offer| offer.app.app_id)
        .collect()
}

/// Every deal that passes the filters, best first, with the caveats the
/// filtering produced.
fn offers<'a>(input: &'a DealInput<'a>) -> Screened<'a> {
    let request = input.request;
    let owned: BTreeSet<AppId> = input.owned.iter().map(|g| g.app_id).collect();
    let wished: BTreeSet<AppId> = input.wishlist.iter().map(|w| w.app_id).collect();
    let constraints = Constraints::compile(input.memories, input.now);
    let unique: BTreeMap<AppId, &StoreApp> = input.apps.iter().map(|a| (a.app_id, a)).collect();

    let mut caveats: Vec<String> = Vec::new();
    let mut excluded = Vec::new();
    let mut offers = Vec::new();
    let mut unconfirmed = 0_usize;
    for app in unique.into_values() {
        let on_wishlist = wished.contains(&app.app_id);
        let featured = input.featured.list_of(app.app_id).is_some();
        let in_scope =
            (request.include_wishlist && on_wishlist) || (request.include_store && featured);
        let Some(price) = discount_of(app).filter(|_| in_scope && !owned.contains(&app.app_id))
        else {
            continue;
        };
        // The discount was there when the page was fetched; whether it
        // still is cannot be said while the store is unreachable.
        if input.stale.contains_key(&app.app_id) {
            unconfirmed += 1;
            continue;
        }
        if !within_request(price, request) {
            continue;
        }
        let fit = input.taste.score(app);
        let rules = constraints.evaluate(app, false);
        for caveat in &rules.caveats {
            if !caveats.contains(caveat) {
                caveats.push(caveat.clone());
            }
        }
        let at_historic_low = input
            .price_history
            .get(&app.app_id)
            .is_some_and(|history| at_historic_low(price, history));
        let usable = input.taste.is_usable();
        if let Some((reason, memory_id)) = objection(&fit, &rules) {
            // Ranked as it would have been without the memory, so the
            // report can name the strongest removed deals.
            let fit_without = FitScore {
                score: fit.unblocked_score,
                ..fit
            };
            let score = deal_score(app, price, &fit_without, &rules, at_historic_low, usable);
            excluded.push((
                score,
                Exclusion {
                    app_id: app.app_id,
                    name: app.name.clone(),
                    reason,
                    memory_id: Some(memory_id),
                },
            ));
            continue;
        }
        let score = deal_score(app, price, &fit, &rules, at_historic_low, usable);
        offers.push(Offer {
            app,
            price,
            fit,
            rules,
            on_wishlist,
            at_historic_low,
            score,
        });
    }
    offers.sort_by(offer_order);
    if unconfirmed > 0 {
        let games = if unconfirmed == 1 {
            "game that was discounted when last seen is not listed: Steam could not be reached, so its current price is"
        } else {
            "games that were discounted when last seen are not listed: Steam could not be reached, so their current prices are"
        };
        caveats.push(format!("{unconfirmed} {games} unknown."));
    }
    if !excluded.is_empty() {
        let games = if excluded.len() == 1 {
            "game was"
        } else {
            "games were"
        };
        caveats.push(format!(
            "{} discounted {games} left out because of your saved preferences and rules.",
            excluded.len()
        ));
    }
    Screened {
        offers,
        excluded,
        caveats,
    }
}

/// The price of a released, discounted game that is sold in the region.
fn discount_of(app: &StoreApp) -> Option<&Price> {
    let sellable = app.kind == AppKind::Game
        && !app.release.coming_soon
        && !app.is_free
        && app.availability.is_available();
    app.price
        .as_ref()
        .filter(|price| sellable && price.is_discounted())
}

fn within_request(price: &Price, request: &DealRequest) -> bool {
    let deep_enough = request
        .min_discount_percent
        .is_none_or(|minimum| price.discount_percent >= minimum);
    let cheap_enough = request
        .max_price_cents
        .is_none_or(|ceiling| price.final_cents <= ceiling);
    deep_enough && cheap_enough
}

/// The deal score, not capped at 100: see the module documentation.
fn deal_score(
    app: &StoreApp,
    price: &Price,
    fit: &FitScore,
    rules: &Evaluation,
    at_low: bool,
    usable: bool,
) -> f64 {
    let reviews = app.reviews.as_ref();
    let taste_part = if usable {
        (W_FIT, f64::from(fit.score) / 100.0)
    } else {
        (W_POPULARITY, popularity(reviews))
    };
    let parts = [
        (W_DEPTH, deal_depth(price)),
        (W_QUALITY, quality(reviews)),
        taste_part,
    ];
    let weight: f64 = parts.iter().map(|(w, _)| w).sum();
    let value: f64 = parts.iter().map(|(w, v)| w * v).sum();
    let bonus = if at_low { HISTORIC_LOW_BONUS } else { 0.0 };
    let unverified = if rules.unverified.is_empty() {
        0.0
    } else {
        UNVERIFIED_PENALTY
    };
    (100.0 * value / weight + bonus - unverified).max(0.0)
}

fn offer_order(a: &Offer, b: &Offer) -> Ordering {
    b.score
        .total_cmp(&a.score)
        .then_with(|| a.app.name.to_lowercase().cmp(&b.app.name.to_lowercase()))
        .then_with(|| a.app.app_id.cmp(&b.app.app_id))
}

fn explain(offer: &Offer, input: &DealInput<'_>) -> Deal {
    let usable = input.taste.is_usable();
    let mut game = GameCard::from_store(offer.app);
    game.on_wishlist = offer.on_wishlist;
    let mut reasons = vec![offer_sentence(offer.price)];
    if offer.at_historic_low {
        reasons.push("Matches or beats the lowest recorded price.".to_owned());
    }
    if offer.on_wishlist {
        reasons.push("On your wishlist.".to_owned());
    }
    if usable && offer.fit.known && offer.fit.score >= NOTABLE_FIT {
        let named: Vec<&String> = offer.fit.liked_traits.iter().take(3).collect();
        let shares = if named.is_empty() {
            String::new()
        } else {
            format!(": shares {} with games you play", text::list(&named))
        };
        reasons.push(format!("Taste fit {}/100{shares}.", offer.fit.score));
    }
    if let Some((ratio, reviews)) = review_share(offer.app.reviews.as_ref())
        && ratio >= NOTABLE_REVIEWS
        && reviews.total() >= MIN_REVIEWS
    {
        reasons.push(format!(
            "{}% of {} user reviews are positive.",
            percent(ratio),
            count(reviews.total())
        ));
    }
    Deal {
        game,
        deal_score: text::score(offer.score),
        taste_score: (usable && offer.fit.known).then_some(offer.fit.score),
        at_historic_low: offer.at_historic_low,
        seen_on: input.featured.list_of(offer.app.app_id),
        reasons,
        cautions: offer
            .rules
            .unverified
            .iter()
            .map(|open| open.reason.clone())
            .collect(),
        memory_ids: applied_memories(&offer.fit, &offer.rules),
    }
}

/// The discount, with its end date when Steam gives one.
fn offer_sentence(price: &Price) -> String {
    let ends = price
        .discount_ends_at
        .and_then(text::date)
        .map(|date| format!(" The discount ends on {date}."))
        .unwrap_or_default();
    format!("{}{ends}", discount_sentence(price))
}

/// What the wishlist view is built from, fetched beforehand.
#[derive(Debug, Clone, Copy)]
pub struct WishlistInput<'a> {
    pub wishlist: &'a [WishlistItem],
    pub owned: &'a [OwnedGame],
    /// Store data of the wishlist entries.
    pub apps: &'a [StoreApp],
    pub taste: &'a TasteModel,
    pub memories: &'a [Memory],
    pub now: UnixSeconds,
    pub limit: usize,
    /// Which of `apps` are older copies of their store page.
    pub stale: &'a StalePages,
    /// Wishlist entries whose page could not be loaded right now. Every
    /// other entry without a page in `apps` has none on the store.
    pub unresolved: &'a [AppId],
}

/// One wishlist entry with everything computed about it.
struct WishRow<'a> {
    item: &'a WishlistItem,
    app: &'a StoreApp,
    fit: FitScore,
    rules: Evaluation,
    /// The deal score when the entry is discounted.
    deal: Option<f64>,
    objection: Option<(String, MemoryId)>,
}

/// The user's wishlist with current prices: discounted entries first,
/// best deal first, then the rest in the user's own order. Entries a
/// saved memory speaks against (an avoided trait, a broken rule, "not
/// interested") stay on the list, flagged with the reason and the
/// memory, after all others.
///
/// Entries without a store page cannot be shown. They are of two kinds,
/// which are never mixed up: games that are **no longer on the store**
/// (the store has no page for them), and games whose page **could not be
/// loaded right now** and which are still on the wishlist. Each kind is
/// listed by id and counted in its own caveat. An entry that is not sold
/// in the user's country has a page and is shown, saying so. `total`
/// counts every wishlist entry.
pub fn wishlist_view(input: &WishlistInput<'_>) -> WishlistView {
    let (wishlist, taste) = (input.wishlist, input.taste);
    let metadata: BTreeMap<AppId, &StoreApp> = input.apps.iter().map(|a| (a.app_id, a)).collect();
    let owned: BTreeMap<AppId, &OwnedGame> = input.owned.iter().map(|g| (g.app_id, g)).collect();
    let constraints = Constraints::compile(input.memories, input.now);
    let usable = taste.is_usable();
    let mut caveats: Vec<String> = Vec::new();
    let mut rows: Vec<WishRow> = wishlist
        .iter()
        .filter_map(|item| Some((item, *metadata.get(&item.app_id)?)))
        .map(|(item, app)| {
            let fit = taste.score(app);
            let rules = constraints.evaluate(app, owned.contains_key(&app.app_id));
            for caveat in &rules.caveats {
                if !caveats.contains(caveat) {
                    caveats.push(caveat.clone());
                }
            }
            // A discount on an older copy of the page is not counted as
            // being on sale now.
            let deal = discount_of(app)
                .filter(|_| !input.stale.contains_key(&app.app_id))
                .map(|price| deal_score(app, price, &fit, &rules, false, usable));
            WishRow {
                item,
                app,
                objection: objection(&fit, &rules),
                fit,
                rules,
                deal,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.objection
            .is_some()
            .cmp(&b.objection.is_some())
            .then_with(|| b.deal.is_some().cmp(&a.deal.is_some()))
            .then_with(|| b.deal.unwrap_or(0.0).total_cmp(&a.deal.unwrap_or(0.0)))
            .then_with(|| wish_order(a.item, b.item))
    });

    let without_page = || {
        wishlist
            .iter()
            .map(|item| item.app_id)
            .filter(|id| !metadata.contains_key(id))
    };
    let not_loaded: Vec<AppId> = without_page()
        .filter(|id| input.unresolved.contains(id))
        .collect();
    let not_on_store: Vec<AppId> = without_page()
        .filter(|id| !input.unresolved.contains(id))
        .collect();
    if !not_loaded.is_empty() {
        let entries = if not_loaded.len() == 1 {
            "entry could not be loaded right now and is not shown; it is"
        } else {
            "entries could not be loaded right now and are not shown; they are"
        };
        caveats.push(format!(
            "{} wishlist {entries} still on your wishlist. Try again later.",
            not_loaded.len()
        ));
    }
    if !not_on_store.is_empty() {
        let entries = if not_on_store.len() == 1 {
            "entry is"
        } else {
            "entries are"
        };
        caveats.push(format!(
            "{} wishlist {entries} no longer on the store (removed or delisted) and cannot be shown.",
            not_on_store.len()
        ));
    }

    let flagged = rows.iter().filter(|row| row.objection.is_some()).count();
    if flagged > 0 {
        let entries = if flagged == 1 {
            "entry is"
        } else {
            "entries are"
        };
        caveats.push(format!(
            "{flagged} wishlist {entries} flagged because of your saved preferences and rules, and listed last."
        ));
    }
    WishlistView {
        total: wishlist.len() as u32,
        on_sale: rows.iter().filter(|row| row.deal.is_some()).count() as u32,
        items: rows
            .into_iter()
            .take(input.limit.clamp(1, MAX_WISHLIST_ENTRIES))
            .map(|row| {
                let mut game = GameCard::from_store(row.app);
                game.on_wishlist = true;
                game.stale_as_of = input.stale.get(&row.app.app_id).copied();
                game.owned = owned.get(&row.app.app_id).map(|g| Ownership::from(*g));
                let mut memory_ids = applied_memories(&row.fit, &row.rules);
                if let Some((_, id)) = &row.objection
                    && !memory_ids.contains(id)
                {
                    memory_ids.push(id.clone());
                    memory_ids.sort();
                }
                WishlistEntry {
                    game,
                    priority: row.item.priority,
                    added_at: row.item.added_at,
                    taste_score: (usable && row.fit.known).then_some(row.fit.score),
                    blocked_reason: row.objection.map(|(reason, _)| reason),
                    cautions: row
                        .rules
                        .unverified
                        .iter()
                        .map(|open| open.reason.clone())
                        .collect(),
                    memory_ids,
                }
            })
            .collect(),
        not_on_store,
        not_loaded,
        degraded: false,
        store_gaps: None,
        caveats,
    }
}

/// The user's own order: ranked entries by rank, then unranked ones,
/// most recently added first.
fn wish_order(a: &WishlistItem, b: &WishlistItem) -> Ordering {
    let rank = |item: &WishlistItem| (item.priority == 0, item.priority);
    rank(a)
        .cmp(&rank(b))
        .then_with(|| b.added_at.cmp(&a.added_at))
        .then_with(|| a.app_id.cmp(&b.app_id))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::memory::{MemoryId, MemorySource, Rule, Sentiment};
    use crate::model::{PricePoint, ReviewSummary, StoreList};
    use crate::testing::{owned, price, store_app};
    use crate::text::DAY;

    const NOW: UnixSeconds = 1_800_000_000;
    const SOULS: &[&str] = &["Souls-like", "Dark Fantasy", "Action RPG", "Difficult"];
    const FARM: &[&str] = &["Farming Sim", "Life Sim", "Relaxing", "Pixel Graphics"];

    #[derive(Default)]
    struct World {
        owned: Vec<OwnedGame>,
        wishlist: Vec<WishlistItem>,
        featured: FeaturedLists,
        apps: Vec<StoreApp>,
        memories: Vec<Memory>,
        history: BTreeMap<AppId, PriceHistory>,
        /// Pages that are older copies: when each was fetched.
        stale: StalePages,
        /// Wishlist entries whose page could not be loaded.
        unresolved: Vec<AppId>,
    }

    impl World {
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

        fn wish(mut self, app: StoreApp) -> Self {
            self.wishlist.push(WishlistItem {
                app_id: app.app_id,
                priority: self.wishlist.len() as u32 + 1,
                added_at: None,
            });
            self.apps.push(app);
            self
        }

        fn special(mut self, app: StoreApp) -> Self {
            self.featured.specials.push(app.app_id);
            self.apps.push(app);
            self
        }

        fn low(mut self, app: u32, cents: u64) -> Self {
            let history = PriceHistory {
                steam_low: Some(PricePoint {
                    currency: "USD".into(),
                    cents,
                    discount_percent: 50,
                    at: None,
                    shop: "Steam".into(),
                }),
                ..PriceHistory::default()
            };
            self.history.insert(AppId(app), history);
            self
        }

        fn remember(mut self, id: &str, rule: Rule) -> Self {
            self.memories.push(Memory {
                id: MemoryId(id.to_owned()),
                text: "user statement".to_owned(),
                rule: Some(rule),
                source: MemorySource::Conversation,
                created_at: 0,
                updated_at: 0,
                expires_at: None,
            });
            self
        }

        fn run(&self, request: &DealRequest) -> DealSet {
            let taste = TasteModel::build(&self.owned, &self.apps, &self.memories, NOW);
            deals(&self.input(&taste, request))
        }

        fn input<'a>(&'a self, taste: &'a TasteModel, request: &'a DealRequest) -> DealInput<'a> {
            DealInput {
                owned: &self.owned,
                wishlist: &self.wishlist,
                featured: &self.featured,
                apps: &self.apps,
                taste,
                memories: &self.memories,
                price_history: &self.history,
                request,
                now: NOW,
                stale: &self.stale,
            }
        }

        fn view(&self, limit: usize) -> WishlistView {
            let taste = TasteModel::build(&self.owned, &self.apps, &self.memories, NOW);
            wishlist_view(&WishlistInput {
                wishlist: &self.wishlist,
                owned: &self.owned,
                apps: &self.apps,
                taste: &taste,
                memories: &self.memories,
                now: NOW,
                limit,
                stale: &self.stale,
                unresolved: &self.unresolved,
            })
        }
    }

    fn on_sale(id: u32, name: &str, tags: &[&str], discount: u8) -> StoreApp {
        let mut app = store_app(id, name, tags);
        app.price = Some(price("USD", 3999, discount));
        app
    }

    fn names(set: &DealSet) -> Vec<&str> {
        set.items.iter().map(|d| d.game.name.as_str()).collect()
    }

    #[test]
    fn only_discounted_unowned_released_games_are_deals() {
        let mut unreleased = on_sale(13, "Soon", SOULS, 10);
        unreleased.release.coming_soon = true;
        let mut dlc = on_sale(14, "Expansion", SOULS, 50);
        dlc.kind = AppKind::Dlc;
        let mut world = World::souls_fan()
            .special(on_sale(10, "Deal", SOULS, 50))
            .special(on_sale(11, "Full Price", SOULS, 0))
            .special(unreleased)
            .special(dlc)
            .special(on_sale(15, "Not Featured", SOULS, 50));
        world.featured.specials.retain(|id| *id != AppId(15));
        world.featured.specials.push(AppId(1));
        world.apps[0].price = Some(price("USD", 3999, 90));
        let set = world.run(&DealRequest::default());
        assert_eq!(names(&set), ["Deal"]);
        assert_eq!(set.items[0].seen_on, Some(StoreList::Specials));
        assert!(!set.items[0].game.on_wishlist);
    }

    #[test]
    fn fit_outweighs_a_deeper_discount() {
        let world = World::souls_fan()
            .special(on_sale(10, "Souls Deal", SOULS, 40))
            .special(on_sale(11, "Farm Deal", FARM, 60));
        let set = world.run(&DealRequest::default());
        assert_eq!(names(&set), ["Souls Deal", "Farm Deal"]);
        assert!(set.items[0].taste_score.unwrap() > 80);
        assert_eq!(
            set.items[0].reasons[0],
            "40% off: 23.99 USD instead of 39.99 USD."
        );
        assert!(
            set.items[0]
                .reasons
                .iter()
                .any(|r| r.starts_with("Taste fit "))
        );
        assert!(
            set.items[1]
                .reasons
                .iter()
                .all(|r| !r.starts_with("Taste fit "))
        );
    }

    #[test]
    fn a_deeper_discount_wins_between_equal_games() {
        let world = World::souls_fan()
            .special(on_sale(10, "Alpha", SOULS, 30))
            .special(on_sale(11, "Beta", SOULS, 70));
        let set = world.run(&DealRequest::default());
        assert_eq!(names(&set), ["Beta", "Alpha"]);
    }

    #[test]
    fn the_historic_low_is_flagged_and_rewarded() {
        let world = World::souls_fan()
            .special(on_sale(10, "Alpha", SOULS, 50))
            .special(on_sale(11, "Beta", SOULS, 50))
            .low(10, 1500)
            .low(11, 1999);
        let set = world.run(&DealRequest::default());
        assert_eq!(names(&set), ["Beta", "Alpha"]);
        assert!(set.items[0].at_historic_low && !set.items[1].at_historic_low);
        assert_eq!(set.items[0].deal_score, set.items[1].deal_score + 10);
        assert!(
            set.items[0]
                .reasons
                .contains(&"Matches or beats the lowest recorded price.".to_owned())
        );
    }

    #[test]
    fn lows_in_another_currency_are_not_compared() {
        let mut history = PriceHistory {
            all_time_low: Some(PricePoint {
                currency: "EUR".into(),
                cents: 5000,
                discount_percent: 0,
                at: None,
                shop: "Other".into(),
            }),
            ..PriceHistory::default()
        };
        let current = price("USD", 3999, 50);
        assert!(!at_historic_low(&current, &history));
        history.steam_low = Some(PricePoint {
            currency: "usd".into(),
            cents: 1999,
            discount_percent: 50,
            at: None,
            shop: "Steam".into(),
        });
        assert!(at_historic_low(&current, &history));
    }

    /// The same low as buy advice: Steam's own when it is a real price,
    /// whatever another shop once charged.
    #[test]
    fn the_low_is_the_one_buy_advice_uses() {
        let low = |cents, shop: &str| {
            Some(PricePoint {
                currency: "EUR".into(),
                cents,
                discount_percent: 50,
                at: None,
                shop: shop.into(),
            })
        };
        let history = PriceHistory {
            steam_low: low(999, "Steam"),
            all_time_low: low(849, "Other"),
            ..PriceHistory::default()
        };
        assert!(at_historic_low(&price("EUR", 1998, 50), &history));
        assert!(!at_historic_low(&price("EUR", 2998, 50), &history));

        // A giveaway is not a price: the next recorded low counts.
        let giveaway = PriceHistory {
            steam_low: low(0, "Steam"),
            all_time_low: low(999, "Other"),
            ..PriceHistory::default()
        };
        assert!(at_historic_low(&price("EUR", 1998, 50), &giveaway));
        assert!(!at_historic_low(&price("EUR", 2998, 50), &giveaway));
    }

    #[test]
    fn wishlist_and_store_can_be_selected() {
        let world = World::souls_fan()
            .wish(on_sale(10, "Wished", SOULS, 50))
            .special(on_sale(11, "Featured", SOULS, 50));
        let wishlist_only = world.run(&DealRequest {
            include_store: false,
            ..DealRequest::default()
        });
        assert_eq!(names(&wishlist_only), ["Wished"]);
        assert!(wishlist_only.items[0].game.on_wishlist);
        assert_eq!(wishlist_only.items[0].seen_on, None);
        assert!(
            wishlist_only.items[0]
                .reasons
                .contains(&"On your wishlist.".to_owned())
        );
        let store_only = world.run(&DealRequest {
            include_wishlist: false,
            ..DealRequest::default()
        });
        assert_eq!(names(&store_only), ["Featured"]);
        let neither = world.run(&DealRequest {
            include_wishlist: false,
            include_store: false,
            ..DealRequest::default()
        });
        assert!(neither.items.is_empty());
    }

    #[test]
    fn request_bounds_filter_deals() {
        let world = World::souls_fan()
            .special(on_sale(10, "Shallow", SOULS, 20))
            .special(on_sale(11, "Deep", SOULS, 75));
        let deep = world.run(&DealRequest {
            min_discount_percent: Some(50),
            ..DealRequest::default()
        });
        assert_eq!(names(&deep), ["Deep"]);
        let cheap = world.run(&DealRequest {
            max_price_cents: Some(1000),
            ..DealRequest::default()
        });
        assert_eq!(names(&cheap), ["Deep"]);
        let one = world.run(&DealRequest {
            limit: 1,
            ..DealRequest::default()
        });
        assert_eq!(one.items.len(), 1);
    }

    #[test]
    fn memories_remove_deals_and_say_so() {
        let world = World::souls_fan()
            .special(on_sale(10, "Horror Deal", &["Horror", "Souls-like"], 80))
            .special(on_sale(11, "Pricey Deal", SOULS, 10))
            .special(on_sale(12, "Good Deal", SOULS, 60))
            .remember(
                "avoid",
                Rule::Taste {
                    subject: "horror".into(),
                    sentiment: Sentiment::Avoid,
                },
            )
            .remember(
                "budget",
                Rule::Budget {
                    max_price_cents: 2000,
                    currency: "USD".into(),
                },
            );
        let set = world.run(&DealRequest::default());
        assert_eq!(names(&set), ["Good Deal"]);
        assert_eq!(
            set.caveats,
            ["2 discounted games were left out because of your saved preferences and rules."]
        );
    }

    #[test]
    fn without_a_taste_model_deals_fall_back_to_quality_and_popularity() {
        let mut gem = on_sale(10, "Popular", SOULS, 50);
        gem.reviews = Some(ReviewSummary {
            positive: 95_000,
            negative: 5_000,
            label: None,
        });
        let mut obscure = on_sale(11, "Obscure", FARM, 50);
        obscure.reviews = Some(ReviewSummary {
            positive: 57,
            negative: 3,
            label: None,
        });
        let world = World::default().special(gem).special(obscure);
        let set = world.run(&DealRequest::default());
        assert_eq!(names(&set), ["Popular", "Obscure"]);
        assert!(set.items.iter().all(|d| d.taste_score.is_none()));
        assert!(set.caveats[0].contains("too small to infer taste"));
    }

    #[test]
    fn history_candidates_are_the_best_deals_without_history() {
        let world = World::souls_fan()
            .special(on_sale(10, "Alpha", SOULS, 30))
            .special(on_sale(11, "Beta", SOULS, 70))
            .special(on_sale(12, "Gamma", FARM, 50));
        let taste = TasteModel::build(&world.owned, &world.apps, &[], NOW);
        let request = DealRequest::default();
        let ids = history_candidates(&world.input(&taste, &request), 2);
        assert_eq!(ids, [AppId(11), AppId(10)]);
    }

    #[test]
    fn the_wishlist_view_puts_deals_first_then_the_users_order() {
        let mut ended = on_sale(13, "Ends Soon", SOULS, 30);
        ended.price.as_mut().unwrap().discount_ends_at = Some(NOW + 2 * DAY);
        let mut world = World::souls_fan()
            .wish(on_sale(10, "First", SOULS, 0))
            .wish(on_sale(11, "Second", SOULS, 0))
            .wish(on_sale(12, "Third On Sale", SOULS, 60))
            .wish(ended);
        world.wishlist.push(WishlistItem {
            app_id: AppId(999),
            priority: 9,
            added_at: None,
        });
        world.wishlist.push(WishlistItem {
            app_id: AppId(1),
            priority: 0,
            added_at: None,
        });
        let view = world.view(50);
        let names: Vec<&str> = view.items.iter().map(|e| e.game.name.as_str()).collect();
        assert_eq!(
            names,
            ["Third On Sale", "Ends Soon", "First", "Second", "Souls 1"]
        );
        assert_eq!((view.total, view.on_sale), (6, 2));
        assert_eq!(
            view.caveats,
            [
                "1 wishlist entry is no longer on the store (removed or delisted) and cannot be shown."
            ]
        );
        assert_eq!(view.not_on_store, [AppId(999)]);
        assert!(view.not_loaded.is_empty());
        assert!(view.items.iter().all(|e| e.game.on_wishlist));
        assert!(view.items[0].taste_score.unwrap() > 80);
        assert!(
            view.items[4].game.owned.is_some(),
            "bought since wishlisting"
        );
        assert_eq!(world.view(2).items.len(), 2);
        assert_eq!(world.view(2).total, 6);
    }

    #[test]
    fn wishlist_entries_without_a_page_are_gone_or_not_loaded_never_mixed_up() {
        let mut world = World::souls_fan().wish(on_sale(10, "Here", SOULS, 0));
        for id in [900, 901, 902] {
            world.wishlist.push(WishlistItem {
                app_id: AppId(id),
                priority: 0,
                added_at: None,
            });
        }
        // 900 has no store page; 901 and 902 could not be looked up.
        world.unresolved = vec![AppId(901), AppId(902)];
        let view = world.view(50);
        assert_eq!(view.not_on_store, [AppId(900)]);
        assert_eq!(view.not_loaded, [AppId(901), AppId(902)]);
        assert_eq!(
            view.caveats,
            [
                "2 wishlist entries could not be loaded right now and are not shown; they are still on your wishlist. Try again later.",
                "1 wishlist entry is no longer on the store (removed or delisted) and cannot be shown.",
            ]
        );
        assert_eq!(view.total, 4);
    }

    #[test]
    fn a_region_locked_wishlist_entry_is_shown_and_is_no_deal() {
        let locked = crate::testing::region_locked(on_sale(10, "Locked", SOULS, 60));
        let world = World::souls_fan().wish(locked);
        let view = world.view(50);
        assert_eq!(view.items.len(), 1);
        assert_eq!(
            view.items[0].game.availability,
            crate::model::Availability::NotSoldInCountry
        );
        assert_eq!(view.on_sale, 0);
        assert!(view.not_on_store.is_empty() && view.not_loaded.is_empty());
        let set = world.run(&DealRequest::default());
        assert!(set.items.is_empty(), "{:#?}", set.items);
    }

    #[test]
    fn an_older_copy_of_a_page_is_shown_with_its_age_and_is_no_deal() {
        let mut world = World::souls_fan()
            .wish(on_sale(10, "Was On Sale", SOULS, 60))
            .wish(on_sale(11, "Is On Sale", SOULS, 50));
        world.stale.insert(AppId(10), NOW - 3 * DAY);
        let view = world.view(50);
        assert_eq!(view.on_sale, 1, "only the price confirmed just now");
        let old = view
            .items
            .iter()
            .find(|e| e.game.app_id == AppId(10))
            .unwrap();
        assert_eq!(old.game.stale_as_of, Some(NOW - 3 * DAY));
        assert_eq!(view.items[0].game.name, "Is On Sale");

        let set = world.run(&DealRequest::default());
        let names: Vec<&str> = set.items.iter().map(|d| d.game.name.as_str()).collect();
        assert_eq!(names, ["Is On Sale"]);
        assert_eq!(
            set.caveats,
            [
                "1 game that was discounted when last seen is not listed: Steam could not be reached, so its current price is unknown."
            ]
        );
    }

    #[test]
    fn an_empty_wishlist_is_an_empty_view() {
        let view = World::default().view(10);
        assert!(view.items.is_empty() && view.caveats.is_empty());
        assert_eq!((view.total, view.on_sale), (0, 0));
    }

    #[test]
    fn discount_end_dates_are_stated() {
        let mut app = on_sale(10, "Deal", SOULS, 50);
        app.price.as_mut().unwrap().discount_ends_at = Some(NOW);
        let world = World::souls_fan().special(app);
        let set = world.run(&DealRequest::default());
        assert_eq!(
            set.items[0].reasons[0],
            "50% off: 19.99 USD instead of 39.99 USD. The discount ends on 2027-01-15."
        );
    }

    #[test]
    fn deal_scores_stay_in_range() {
        let mut odd = on_sale(10, "Odd", &[], 100);
        odd.reviews = None;
        odd.price = Some(Price {
            currency: String::new(),
            initial_cents: u64::MAX,
            final_cents: 0,
            discount_percent: 255,
            discount_ends_at: Some(i64::MAX),
        });
        let world = World::souls_fan().special(odd).low(10, 0);
        let set = world.run(&DealRequest::default());
        assert_eq!(set.items.len(), 1);
        assert!(set.items[0].deal_score <= 100);
    }
}
