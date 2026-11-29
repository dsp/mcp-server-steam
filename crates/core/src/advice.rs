//! Buy advice for one game.
//!
//! # How the verdict is reached
//!
//! **Decisive checks**, in order; the first that applies ends the
//! analysis:
//!
//! 1. the user owns the game → `AlreadyOwned`;
//! 2. it is not released → `NotReleased`;
//! 3. it is free → `Free`;
//! 4. a memory hard-blocks it (an avoided trait, "not interested"), or a
//!    platform or minimum-review rule is unmet → `Skip`, with the memory
//!    as a weight-3 factor.
//!
//! **Otherwise** three judgements are formed from the factors:
//!
//! - *fit*: strong (taste fit ≥ 80), good (≥ 65), middling, poor (< 40),
//!   or unknown when the taste model is unusable or the game has no tags;
//! - *reception*: good (≥ 80% positive of at least 50 reviews), mixed,
//!   poor (< 50%), or unknown with fewer than 50 reviews;
//! - *price*: **good** when it is at or within 5% of the lowest recorded
//!   price, or discounted by a third or more with no record of a clearly
//!   lower price; **likely to improve** when it is over the user's budget
//!   or under their minimum discount, when it is undiscounted and has
//!   been at least 30% cheaper, or when it is undiscounted and a seasonal
//!   sale is estimated to start within 30 days.
//!
//! and combined:
//!
//! | Situation                                               | Verdict       |
//! |---------------------------------------------------------|---------------|
//! | poor fit or poor reception                              | `Skip`        |
//! | wanted, price likely to improve                         | `WaitForSale` |
//! | wanted, good price                                      | `BuyNow`      |
//! | strong fit, good reception, nothing suggests waiting    | `BuyNow`      |
//! | anything else                                           | `Consider`    |
//!
//! "Wanted" means a good or strong fit without mixed reception, or, when
//! the fit is unknown, good reception: someone asking about a specific
//! game is presumably interested in it.
//!
//! **Confidence** counts evidence: a usable taste judgement is worth two
//! points, at least 500 reviews one, price history one. Four points are
//! `High`, three `Medium`, fewer `Low`. Without knowing the user's taste
//! the advice is therefore never better than `Low`.

use crate::constraints::{ConstraintKind, Constraints, Evaluation, Violation};
use crate::memory::{GameVerdict, Memory, Sentiment};
use crate::model::{AppKind, OwnedGame, Price, PriceHistory, PricePoint, StoreApp, UnixSeconds};
use crate::output::{
    BuyAdvice, Confidence, Direction, Factor, GameCard, Ownership, Signal, TasteMatch, Verdict,
    hours,
};
use crate::recommend::{discount_sentence, notes, recent_decline, review_share};
use crate::sales::{self, SaleOutlook};
use crate::taste::{FitScore, TasteModel};
use crate::text::{self, count, money, percent};

/// Taste fit from which a game counts as a strong or good match, and
/// below which as a poor one. The fit scale is neutral at 50; 65 needs
/// several shared traits the user demonstrably likes, 80 a core genre.
const STRONG_FIT: u8 = 80;
const GOOD_FIT: u8 = 65;
const POOR_FIT: u8 = 40;

/// Review shares that separate good, mixed and poor reception. They
/// follow Steam's own labels: 80% is "Very Positive" territory, under
/// 70% is "Mixed"; under 50% most players advise against the game.
const GOOD_RECEPTION: f64 = 0.80;
const EXCELLENT_RECEPTION: f64 = 0.90;
const MIXED_RECEPTION: f64 = 0.70;
const POOR_RECEPTION: f64 = 0.50;
const DISMAL_RECEPTION: f64 = 0.40;

/// Fewest reviews for the share to be judged at all, and for it to count
/// as solid evidence toward confidence.
const MIN_REVIEWS: u32 = 50;
const SOLID_REVIEWS: u32 = 500;

/// How close to the lowest recorded price still counts as "at the low".
/// Five percent absorbs rounding and regional price adjustments.
const NEAR_LOW_TOLERANCE: f64 = 0.05;

/// How much cheaper the game must have been for an undiscounted price to
/// be called likely to improve. Under 30%, waiting saves little.
const WORTH_WAITING_PERCENT: u8 = 30;

/// How much cheaper the game must have been for a current discount not
/// to be called a good price.
const BETTER_SEEN_PERCENT: u8 = 25;

/// Discount from which the price is good absent contrary history: a
/// third off is more than routine weekly deals usually give.
const GOOD_DISCOUNT_PERCENT: u8 = 33;

/// Discount from which the discount itself is a weight-2 reason.
const DEEP_DISCOUNT_PERCENT: u8 = 50;

/// How many days ahead a seasonal sale counts as "near". A month is
/// about as long as most people will happily postpone a purchase.
const NEAR_SALE_DAYS: u32 = 30;

/// How many similar unplayed games make the backlog a weight-2 factor.
const CROWDED_BACKLOG: usize = 3;

/// Whether the price tracker could be consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceHistoryStatus<'a> {
    Available(&'a PriceHistory),
    /// The tracker has no record of the game.
    Unknown,
    /// No tracker is configured.
    NotConfigured,
    /// The tracker failed or timed out.
    Unavailable,
}

/// Whether the user's library could be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryAccess {
    Available,
    /// Steam hides the library from us.
    Private,
    /// The lookup failed for another reason.
    Unavailable,
}

/// Everything the advice needs, fetched beforehand.
#[derive(Debug, Clone)]
pub struct AdviceInput<'a> {
    pub app: &'a StoreApp,
    /// The user's copy, when they own the game.
    pub owned: Option<&'a OwnedGame>,
    pub on_wishlist: bool,
    /// For DLC: whether the user owns the base game, when known.
    pub owns_base_game: Option<bool>,
    pub taste: &'a TasteModel,
    pub library: LibraryAccess,
    pub memories: &'a [Memory],
    pub price_history: PriceHistoryStatus<'a>,
    pub now: UnixSeconds,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    Strong,
    Good,
    Middling,
    Poor,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reception {
    Good,
    Mixed,
    Poor,
    Unknown,
}

/// The analysis in progress.
struct Weighing<'a> {
    input: &'a AdviceInput<'a>,
    fit: FitScore,
    rules: Evaluation,
    outlook: SaleOutlook,
    factors: Vec<Factor>,
    missing: Vec<String>,
    /// Points toward confidence.
    evidence: u8,
    price_is_good: bool,
    price_will_improve: bool,
}

/// Advises on buying one game now.
pub fn advise(input: &AdviceInput<'_>) -> BuyAdvice {
    let mut weighing = Weighing::new(input);
    let (verdict, confidence) = match weighing.decisive() {
        Some(verdict) => (verdict, Confidence::High),
        None => weighing.weigh(),
    };
    weighing.finish(verdict, confidence)
}

impl<'a> Weighing<'a> {
    fn new(input: &'a AdviceInput<'a>) -> Self {
        let constraints = Constraints::compile(input.memories, input.now);
        Weighing {
            input,
            fit: input.taste.score(input.app),
            rules: constraints.evaluate(input.app, input.owned.is_some()),
            outlook: sales::outlook(input.now),
            factors: Vec::new(),
            missing: Vec::new(),
            evidence: 0,
            price_is_good: false,
            price_will_improve: false,
        }
    }

    fn add(&mut self, signal: Signal, direction: Direction, weight: u8, detail: String) {
        self.factors.push(Factor {
            signal,
            direction,
            weight,
            detail,
            memory_id: None,
        });
    }

    fn add_rule(&mut self, signal: Signal, weight: u8, violation: &Violation) {
        self.factors.push(Factor {
            signal,
            direction: Direction::Against,
            weight,
            detail: violation.reason.clone(),
            memory_id: Some(violation.memory_id.clone()),
        });
    }

    /// The checks that settle the verdict on their own.
    fn decisive(&mut self) -> Option<Verdict> {
        let app = self.input.app;
        if let Some(game) = self.input.owned {
            let played = if game.playtime_minutes == 0 {
                "have never launched it".to_owned()
            } else {
                format!("have played it for {} hours", hours(game.playtime_minutes))
            };
            let detail = format!("You already own this game and {played}.");
            self.add(Signal::Ownership, Direction::Neutral, 3, detail);
            return Some(Verdict::AlreadyOwned);
        }
        if app.release.coming_soon {
            let planned = app
                .release
                .date
                .as_ref()
                .map(|date| format!(" (planned for {date})"))
                .unwrap_or_default();
            let detail = format!("Not released yet{planned}; it can be wishlisted, not bought.");
            self.add(Signal::Release, Direction::Against, 3, detail);
            self.blocking_memories();
            return Some(Verdict::NotReleased);
        }
        if app.is_free {
            let detail = "Free to play: there is nothing to buy.".to_owned();
            self.add(Signal::Price, Direction::Neutral, 3, detail);
            self.blocking_memories();
            return Some(Verdict::Free);
        }
        self.blocking_memories().then_some(Verdict::Skip)
    }

    /// Adds a weight-3 factor for each memory that rules the game out.
    /// Returns whether there was one.
    fn blocking_memories(&mut self) -> bool {
        let before = self.factors.len();
        if let Some(block) = self.fit.blocked.clone() {
            self.factors.push(Factor {
                signal: Signal::Memory,
                direction: Direction::Against,
                weight: 3,
                detail: block.reason,
                memory_id: Some(block.memory_id),
            });
        }
        let hard_rules = [
            (ConstraintKind::Platform, Signal::Platform),
            (ConstraintKind::MinReviewScore, Signal::Reviews),
        ];
        for violation in self.rules.violations.clone() {
            if let Some((_, signal)) = hard_rules.iter().find(|(kind, _)| *kind == violation.kind) {
                self.add_rule(*signal, 3, &violation);
            }
        }
        self.factors.len() > before
    }

    /// Gathers every factor and combines them into a verdict.
    fn weigh(&mut self) -> (Verdict, Confidence) {
        let reception = self.reception();
        let fit = self.taste_fit();
        self.remembered_preferences();
        match self.input.app.price.clone() {
            Some(price) => {
                self.current_offer(&price);
                self.price_history(&price);
                self.sale_timing(&price);
                self.spending_rules();
            }
            None => self
                .missing
                .push("Current price: the store lists none for your region.".to_owned()),
        }
        self.backlog();
        self.circumstances();
        let confidence = match self.evidence {
            4.. => Confidence::High,
            3 => Confidence::Medium,
            _ => Confidence::Low,
        };
        (self.verdict(fit, reception), confidence)
    }

    fn verdict(&self, fit: Fit, reception: Reception) -> Verdict {
        if fit == Fit::Poor || reception == Reception::Poor {
            return Verdict::Skip;
        }
        if self.input.app.price.is_none() {
            return Verdict::Consider;
        }
        let wanted = match fit {
            Fit::Strong | Fit::Good => reception != Reception::Mixed,
            Fit::Unknown => reception == Reception::Good,
            Fit::Middling | Fit::Poor => false,
        };
        let sure_thing = fit == Fit::Strong && reception == Reception::Good;
        if wanted && self.price_will_improve {
            Verdict::WaitForSale
        } else if (wanted && self.price_is_good) || (sure_thing && !self.price_will_improve) {
            Verdict::BuyNow
        } else {
            Verdict::Consider
        }
    }

    /// Reviews: share, volume and the recent trend.
    fn reception(&mut self) -> Reception {
        let app = self.input.app;
        let Some((ratio, reviews)) = review_share(app.reviews.as_ref()) else {
            self.missing.push("User reviews for this game.".to_owned());
            return Reception::Unknown;
        };
        let total = reviews.total();
        if total >= SOLID_REVIEWS {
            self.evidence += 1;
        }
        let label = reviews
            .label
            .as_ref()
            .map(|label| format!(" ({label})"))
            .unwrap_or_default();
        let share = format!(
            "{}% of {} user reviews are positive{label}",
            percent(ratio),
            count(total)
        );
        let reception = if total < MIN_REVIEWS {
            let detail = format!("{share}; that is too few to judge.");
            self.add(Signal::Reviews, Direction::Neutral, 1, detail);
            Reception::Unknown
        } else {
            let (direction, weight, reception) = judge_reviews(ratio, total);
            self.add(Signal::Reviews, direction, weight, format!("{share}."));
            reception
        };
        if let Some(decline) = recent_decline(app) {
            self.add(Signal::RecentReviews, Direction::Against, 2, decline);
        }
        reception
    }

    /// How well the game matches what the user plays.
    fn taste_fit(&mut self) -> Fit {
        if !self.input.taste.is_usable() {
            self.missing.push(
                match self.input.library {
                    LibraryAccess::Private => {
                        "Play history: your Steam library is private, so the taste fit could not be judged."
                    }
                    LibraryAccess::Unavailable => {
                        "Play history: the Steam library could not be loaded, so the taste fit could not be judged."
                    }
                    LibraryAccess::Available => {
                        "Play history: too few played games to judge the taste fit."
                    }
                }
                .to_owned(),
            );
            return Fit::Unknown;
        }
        if !self.fit.known {
            self.missing.push(
                "Tags and genres for this game, so the taste fit could not be judged.".to_owned(),
            );
            return Fit::Unknown;
        }
        self.evidence += 2;
        let score = self.fit.score;
        let (fit, direction, weight) = match score {
            STRONG_FIT.. => (Fit::Strong, Direction::For, 3),
            GOOD_FIT.. => (Fit::Good, Direction::For, 2),
            POOR_FIT.. => (Fit::Middling, Direction::Neutral, 1),
            _ => (Fit::Poor, Direction::Against, 2),
        };
        let detail = format!("Taste fit {score}/100{}.", self.fit_evidence(direction));
        self.add(Signal::TasteMatch, direction, weight, detail);
        fit
    }

    /// The traits and the played game behind the fit, as a clause.
    fn fit_evidence(&self, direction: Direction) -> String {
        let traits = match direction {
            Direction::Against if !self.fit.disliked_traits.is_empty() => {
                format!(
                    ": has {}, which you tend to avoid",
                    text::list(&self.fit.disliked_traits)
                )
            }
            Direction::Against | Direction::Neutral if self.fit.liked_traits.is_empty() => {
                ": it shares few traits with the games you play".to_owned()
            }
            _ if self.fit.liked_traits.is_empty() => String::new(),
            _ => {
                let named: Vec<&String> = self.fit.liked_traits.iter().take(3).collect();
                format!(": shares {} with games you play", text::list(&named))
            }
        };
        let closest = self
            .input
            .taste
            .similar_played(self.input.app, 1)
            .into_iter()
            .next()
            .filter(|_| direction == Direction::For)
            .map(|game| format!("; closest to {} ({} hours)", game.name, game.playtime_hours))
            .unwrap_or_default();
        format!("{traits}{closest}")
    }

    /// Saved preferences that touch this game without ruling it out.
    fn remembered_preferences(&mut self) {
        for effect in self.fit.memory_effects.clone() {
            let (direction, verb) = match effect.sentiment {
                Sentiment::Love => (Direction::For, "love"),
                Sentiment::Like => (Direction::For, "like"),
                Sentiment::Dislike | Sentiment::Avoid => (Direction::Against, "dislike"),
            };
            self.factors.push(Factor {
                signal: Signal::Memory,
                direction,
                weight: 2,
                detail: format!(
                    "You told us you {verb} {} (saved preference).",
                    effect.trait_name
                ),
                memory_id: Some(effect.memory_id),
            });
        }
        let Some((verdict, memory_id)) = self.input.taste.feedback(self.input.app.app_id) else {
            return;
        };
        let (direction, weight, detail) = match verdict {
            GameVerdict::Loved => (Direction::For, 2, "You told us you loved this game."),
            GameVerdict::Liked => (Direction::For, 1, "You told us you liked this game."),
            GameVerdict::Mixed => (
                Direction::Neutral,
                1,
                "You told us you had mixed feelings about this game.",
            ),
            GameVerdict::Disliked | GameVerdict::NotInterested => return,
        };
        self.factors.push(Factor {
            signal: Signal::Memory,
            direction,
            weight,
            detail: detail.to_owned(),
            memory_id: Some(memory_id.clone()),
        });
    }

    /// The discount on offer right now.
    fn current_offer(&mut self, price: &Price) {
        if !price.is_discounted() {
            let detail = format!(
                "Not discounted: costs {}.",
                money(price.final_cents, &price.currency)
            );
            self.add(Signal::Price, Direction::Neutral, 1, detail);
            return;
        }
        let ends = price
            .discount_ends_at
            .and_then(text::date)
            .map(|date| format!(" The discount ends on {date}."))
            .unwrap_or_default();
        let weight = if price.discount_percent >= DEEP_DISCOUNT_PERCENT {
            2
        } else {
            1
        };
        let detail = format!("{}{ends}", discount_sentence(price));
        self.add(Signal::Price, Direction::For, weight, detail);
        self.price_is_good = price.discount_percent >= GOOD_DISCOUNT_PERCENT;
    }

    /// Where the current price stands against the lowest recorded one.
    fn price_history(&mut self, price: &Price) {
        let history = match self.input.price_history {
            PriceHistoryStatus::Available(history) => history,
            status => {
                self.missing.push(
                    match status {
                        PriceHistoryStatus::NotConfigured => {
                            "Price history: no price tracker is configured."
                        }
                        PriceHistoryStatus::Unknown => {
                            "Price history: the price tracker has no record of this game."
                        }
                        _ => "Price history: the price tracker could not be reached.",
                    }
                    .to_owned(),
                );
                return;
            }
        };
        let same_currency =
            |point: &&PricePoint| point.currency.eq_ignore_ascii_case(&price.currency);
        let lows = [history.steam_low.as_ref(), history.all_time_low.as_ref()];
        let Some(low) = lows.into_iter().flatten().find(same_currency) else {
            self.missing.push(format!(
                "Price history in {}: the price tracker has no prices in the store's currency.",
                price.currency
            ));
            return;
        };
        self.evidence += 1;
        self.compare_with_low(price, low);
        let elsewhere = history
            .best_current_elsewhere
            .as_ref()
            .filter(same_currency)
            .filter(|offer| offer.cents < price.final_cents);
        if let Some(offer) = elsewhere {
            let detail = format!(
                "{} currently sells it for {}.",
                offer.shop,
                money(offer.cents, &offer.currency)
            );
            self.add(Signal::PriceHistory, Direction::Neutral, 1, detail);
        }
    }

    fn compare_with_low(&mut self, price: &Price, low: &PricePoint) {
        let lowest = format!(
            "{}{}",
            money(low.cents, &low.currency),
            low.at
                .and_then(text::date)
                .map(|date| format!(", on {date}"))
                .unwrap_or_default()
        );
        let current = money(price.final_cents, &price.currency);
        let near_low = low.cents as f64 * (1.0 + NEAR_LOW_TOLERANCE);
        let cheaper = cheaper_percent(price.final_cents, low.cents);
        if price.final_cents < low.cents {
            let detail = format!(
                "The current price of {current} is the lowest recorded so far (previous low: {lowest})."
            );
            self.add(Signal::PriceHistory, Direction::For, 3, detail);
            self.price_is_good = true;
        } else if price.final_cents as f64 <= near_low {
            let detail = format!(
                "The current price of {current} is at or within 5% of the lowest recorded price ({lowest})."
            );
            self.add(Signal::PriceHistory, Direction::For, 3, detail);
            self.price_is_good = true;
        } else if !price.is_discounted() && cheaper >= WORTH_WAITING_PERCENT {
            let detail = format!(
                "Has been {cheaper}% cheaper (lowest recorded price: {lowest}) and is not discounted now."
            );
            self.add(Signal::PriceHistory, Direction::Against, 2, detail);
            self.price_will_improve = true;
        } else if price.is_discounted() && cheaper >= BETTER_SEEN_PERCENT {
            let detail = format!(
                "Discounted now, but it has been {cheaper}% cheaper (lowest recorded price: {lowest})."
            );
            self.add(Signal::PriceHistory, Direction::Neutral, 1, detail);
            self.price_is_good = false;
        } else {
            let detail = format!(
                "The lowest recorded price is {lowest}, {cheaper}% below the current {current}."
            );
            self.add(Signal::PriceHistory, Direction::Neutral, 1, detail);
        }
    }

    /// Where today stands in the sale calendar.
    ///
    /// Only a discount that is visible counts as "the sale price is
    /// here". Being inside an estimated window says nothing by itself:
    /// near its estimated start the sale may not have begun, so an
    /// undiscounted game is still worth waiting for, exactly as on the
    /// days before.
    fn sale_timing(&mut self, price: &Price) {
        let discounted = price.is_discounted();
        if let Some(active) = self.outlook.active.clone() {
            let described = active.describe();
            if discounted {
                let detail =
                    format!("{described} The current discount is probably its sale price.");
                self.add(Signal::SaleTiming, Direction::For, 1, detail);
            } else if active.has_started() {
                let detail = format!(
                    "{described} This game shows no discount, so it does not seem to take part."
                );
                self.add(Signal::SaleTiming, Direction::Neutral, 1, detail);
            } else {
                let detail = format!(
                    "{described} Most games are discounted during it, and this one shows no discount yet."
                );
                self.add(Signal::SaleTiming, Direction::Against, 2, detail);
                self.price_will_improve = true;
            }
            return;
        }
        let near = self
            .outlook
            .next
            .as_ref()
            .filter(|sale| sale.days_until <= NEAR_SALE_DAYS && !discounted);
        if let Some(sale) = near {
            let detail = format!(
                "{} Most games are discounted during it.",
                sales::describe_upcoming(sale)
            );
            self.add(Signal::SaleTiming, Direction::Against, 2, detail);
            self.price_will_improve = true;
        }
    }

    /// Budget and minimum-discount memories.
    fn spending_rules(&mut self) {
        for kind in [ConstraintKind::Budget, ConstraintKind::MinDiscount] {
            let Some(violation) = self.rules.violation(kind).cloned() else {
                continue;
            };
            let currency = self.input.app.price.as_ref().map(|p| p.currency.as_str());
            let target = violation
                .target_price_cents
                .zip(currency)
                .map(|(cents, currency)| format!(" Wait for {} or less.", money(cents, currency)))
                .unwrap_or_default();
            self.factors.push(Factor {
                signal: Signal::Memory,
                direction: Direction::Against,
                weight: 3,
                detail: format!("{}{target}", violation.reason),
                memory_id: Some(violation.memory_id),
            });
            self.price_will_improve = true;
            self.price_is_good = false;
        }
        self.missing.extend(self.rules.caveats.iter().cloned());
    }

    /// Similar games the user owns and has not played.
    fn backlog(&mut self) {
        let similar = self
            .input
            .taste
            .similar_in_backlog(self.input.app, CROWDED_BACKLOG + 2);
        if similar.is_empty() {
            return;
        }
        let names: Vec<&str> = similar.iter().take(3).map(|e| e.name.as_str()).collect();
        let (noun, weight) = match similar.len() {
            1 => ("a similar game", 1),
            CROWDED_BACKLOG.. => ("several similar games", 2),
            _ => ("similar games", 1),
        };
        let detail = format!(
            "You already own {noun} you have not played: {}.",
            text::list(&names)
        );
        self.add(Signal::Backlog, Direction::Against, weight, detail);
    }

    /// Early access and DLC.
    fn circumstances(&mut self) {
        let app = self.input.app;
        if app.release.early_access {
            let detail = "In Early Access: the game is unfinished and may change.".to_owned();
            self.add(Signal::Release, Direction::Against, 1, detail);
        }
        if app.kind != AppKind::Dlc {
            return;
        }
        let (direction, weight, detail) = match self.input.owns_base_game {
            Some(false) => (
                Direction::Against,
                2,
                "This is DLC and you do not own the base game.",
            ),
            Some(true) => (Direction::Neutral, 1, "This is DLC for a game you own."),
            None => (
                Direction::Neutral,
                1,
                "This is DLC and needs its base game.",
            ),
        };
        self.add(Signal::Ownership, direction, weight, detail.to_owned());
    }

    fn finish(mut self, verdict: Verdict, confidence: Confidence) -> BuyAdvice {
        let input = self.input;
        let mut game = GameCard::from_store(input.app);
        game.owned = input.owned.map(Ownership::from);
        game.on_wishlist = input.on_wishlist;
        // Most important first; equal weights keep the order of analysis.
        self.factors
            .sort_by_key(|factor| std::cmp::Reverse(factor.weight));
        let taste: Option<TasteMatch> = input
            .taste
            .is_usable()
            .then(|| input.taste.taste_match(input.app));
        let buyable = !matches!(
            verdict,
            Verdict::AlreadyOwned | Verdict::Free | Verdict::NotReleased
        );
        BuyAdvice {
            game,
            verdict,
            confidence,
            factors: self.factors,
            price_history: match input.price_history {
                PriceHistoryStatus::Available(history) => Some(history.clone()),
                _ => None,
            },
            next_major_sale: self.outlook.next.filter(|_| buyable),
            taste,
            notes: notes(input.memories, input.now),
            missing: self.missing,
        }
    }
}

/// Direction, weight and class of a review share with enough reviews.
fn judge_reviews(ratio: f64, total: u32) -> (Direction, u8, Reception) {
    if ratio >= EXCELLENT_RECEPTION && total >= SOLID_REVIEWS {
        (Direction::For, 2, Reception::Good)
    } else if ratio >= GOOD_RECEPTION {
        (Direction::For, 1, Reception::Good)
    } else if ratio >= MIXED_RECEPTION {
        (Direction::Neutral, 1, Reception::Mixed)
    } else if ratio >= POOR_RECEPTION {
        (Direction::Against, 2, Reception::Mixed)
    } else if ratio >= DISMAL_RECEPTION {
        (Direction::Against, 2, Reception::Poor)
    } else {
        (Direction::Against, 3, Reception::Poor)
    }
}

/// By how many percent `low` is below `current`.
fn cheaper_percent(current_cents: u64, low_cents: u64) -> u8 {
    if current_cents == 0 || low_cents >= current_cents {
        return 0;
    }
    let saving = (current_cents - low_cents) as f64 / current_cents as f64;
    percent(saving)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ids::AppId;
    use crate::memory::{MemoryId, MemorySource, PlatformRequirement, Rule};
    use crate::model::{Release, ReviewSummary};
    use crate::testing::{owned, price, store_app};
    use crate::text::DAY;

    /// 2026-11-29: eighteen days before the estimated Winter Sale.
    const NOW: UnixSeconds = 1_795_910_400;
    /// 2026-08-01: no seasonal sale within a month.
    const QUIET: UnixSeconds = 1_785_542_400;
    const SOULS: &[&str] = &["Souls-like", "Dark Fantasy", "Action RPG", "Difficult"];
    const FARM: &[&str] = &["Farming Sim", "Life Sim", "Relaxing", "Pixel Graphics"];

    struct Case {
        owned: Vec<OwnedGame>,
        apps: Vec<StoreApp>,
        memories: Vec<Memory>,
        history: Option<PriceHistory>,
        library: LibraryAccess,
        now: UnixSeconds,
    }

    impl Case {
        /// A player with four Souls-likes at 75 recent hours each.
        fn souls_fan() -> Case {
            let mut case = Case::stranger();
            for id in 1..=4 {
                let name = format!("Souls {id}");
                case.owned.push(OwnedGame {
                    last_played: Some(QUIET - 30 * DAY),
                    ..owned(id, &name, 75 * 60)
                });
                case.apps.push(store_app(id, &name, SOULS));
            }
            case.library = LibraryAccess::Available;
            case
        }

        /// Someone whose library we cannot see.
        fn stranger() -> Case {
            Case {
                owned: Vec::new(),
                apps: Vec::new(),
                memories: Vec::new(),
                history: None,
                library: LibraryAccess::Private,
                now: QUIET,
            }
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

        fn low(mut self, cents: u64) -> Self {
            self.history = Some(PriceHistory {
                steam_low: Some(PricePoint {
                    currency: "USD".into(),
                    cents,
                    discount_percent: 0,
                    at: Some(1_700_000_000),
                    shop: "Steam".into(),
                }),
                ..PriceHistory::default()
            });
            self
        }

        fn advise(&self, app: &StoreApp) -> BuyAdvice {
            let taste = TasteModel::build(&self.owned, &self.apps, &self.memories, self.now);
            advise(&AdviceInput {
                app,
                owned: self.owned.iter().find(|g| g.app_id == app.app_id),
                on_wishlist: false,
                owns_base_game: None,
                taste: &taste,
                library: self.library,
                memories: &self.memories,
                price_history: self.history.as_ref().map_or(
                    PriceHistoryStatus::NotConfigured,
                    PriceHistoryStatus::Available,
                ),
                now: self.now,
            })
        }
    }

    fn souls(discount: u8) -> StoreApp {
        let mut app = store_app(50, "Ember", SOULS);
        app.price = Some(price("USD", 3999, discount));
        app
    }

    fn factor(advice: &BuyAdvice, signal: Signal) -> &Factor {
        advice
            .factors
            .iter()
            .find(|f| f.signal == signal)
            .unwrap_or_else(|| panic!("no {signal:?} factor in {:#?}", advice.factors))
    }

    fn budget(cents: u64) -> Rule {
        Rule::Budget {
            max_price_cents: cents,
            currency: "USD".into(),
        }
    }

    #[test]
    fn test_instants_are_the_dates_they_claim() {
        assert_eq!(text::date(NOW).as_deref(), Some("2026-11-29"));
        assert_eq!(text::date(QUIET).as_deref(), Some("2026-08-01"));
    }

    #[test]
    fn owned_games_are_already_owned() {
        let case = Case::souls_fan();
        let advice = case.advise(&case.apps[0]);
        assert_eq!(advice.verdict, Verdict::AlreadyOwned);
        assert_eq!(advice.confidence, Confidence::High);
        assert_eq!(advice.factors.len(), 1);
        assert_eq!(
            advice.factors[0].detail,
            "You already own this game and have played it for 75 hours."
        );
        assert!(advice.next_major_sale.is_none());
        assert!(advice.game.owned.is_some());
    }

    #[test]
    fn unreleased_games_cannot_be_bought() {
        let mut app = souls(0);
        app.price = None;
        app.release = Release {
            date: Some("2027-03-01".into()),
            coming_soon: true,
            early_access: false,
        };
        let advice = Case::souls_fan().advise(&app);
        assert_eq!(advice.verdict, Verdict::NotReleased);
        assert_eq!(
            advice.factors[0].detail,
            "Not released yet (planned for 2027-03-01); it can be wishlisted, not bought."
        );
    }

    #[test]
    fn free_games_have_nothing_to_buy() {
        let mut app = souls(0);
        app.is_free = true;
        app.price = None;
        let advice = Case::souls_fan().advise(&app);
        assert_eq!(advice.verdict, Verdict::Free);
        assert_eq!(advice.confidence, Confidence::High);
    }

    #[test]
    fn an_avoided_trait_means_skip_with_the_memory() {
        let case = Case::souls_fan().remember(
            "mem_avoid",
            Rule::Taste {
                subject: "dark fantasy".into(),
                sentiment: Sentiment::Avoid,
            },
        );
        let advice = case.advise(&souls(75));
        assert_eq!(advice.verdict, Verdict::Skip);
        assert_eq!(advice.confidence, Confidence::High);
        let memory = factor(&advice, Signal::Memory);
        assert_eq!(memory.weight, 3);
        assert_eq!(memory.direction, Direction::Against);
        assert_eq!(memory.memory_id, Some(MemoryId("mem_avoid".into())));
    }

    #[test]
    fn an_unmet_platform_rule_means_skip() {
        let case = Case::souls_fan().remember(
            "mem_deck",
            Rule::Platform {
                require: PlatformRequirement::DeckVerified,
            },
        );
        let advice = case.advise(&souls(75));
        assert_eq!(advice.verdict, Verdict::Skip);
        let platform = factor(&advice, Signal::Platform);
        assert_eq!(platform.weight, 3);
        assert_eq!(platform.memory_id, Some(MemoryId("mem_deck".into())));
        assert!(platform.detail.contains("unknown"));
    }

    #[test]
    fn a_strong_fit_at_a_deep_discount_is_buy_now() {
        let advice = Case::souls_fan().advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::BuyNow);
        let taste = factor(&advice, Signal::TasteMatch);
        assert_eq!((taste.direction, taste.weight), (Direction::For, 3));
        assert!(taste.detail.starts_with("Taste fit "));
        assert!(
            taste
                .detail
                .contains("shares Souls-like, Dark Fantasy, Action RPG")
        );
        assert!(taste.detail.contains("closest to Souls 1 (75 hours)"));
        assert_eq!(advice.factors[0].weight, 3, "most important first");
        assert_eq!(
            factor(&advice, Signal::Price).detail,
            "50% off: 19.99 USD instead of 39.99 USD."
        );
        assert_eq!(advice.confidence, Confidence::Medium, "no price history");
        assert_eq!(
            advice.missing,
            ["Price history: no price tracker is configured."]
        );
        assert!(advice.taste.is_some());
    }

    #[test]
    fn a_budget_turns_buy_now_into_wait_for_sale() {
        let case = Case::souls_fan().remember("mem_budget", budget(1500));
        let advice = case.advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::WaitForSale);
        let memory = factor(&advice, Signal::Memory);
        assert_eq!(memory.memory_id, Some(MemoryId("mem_budget".into())));
        assert_eq!(
            memory.detail,
            "Costs 19.99 USD, above your budget of 15.00 USD. Wait for 15.00 USD or less."
        );
        assert_eq!(memory.weight, 3);
    }

    #[test]
    fn a_minimum_discount_names_the_price_to_wait_for() {
        let case = Case::souls_fan().remember("mem_min", Rule::MinDiscount { percent: 75 });
        let advice = case.advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::WaitForSale);
        assert!(
            factor(&advice, Signal::Memory)
                .detail
                .ends_with("Wait for 9.99 USD or less.")
        );
    }

    #[test]
    fn at_the_historic_low_is_a_strong_reason_to_buy() {
        let case = Case::souls_fan().low(1950);
        let advice = case.advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::BuyNow);
        assert_eq!(advice.confidence, Confidence::High);
        let history = factor(&advice, Signal::PriceHistory);
        assert_eq!((history.direction, history.weight), (Direction::For, 3));
        assert_eq!(
            history.detail,
            "The current price of 19.99 USD is at or within 5% of the lowest recorded price (19.50 USD, on 2023-11-14)."
        );
        assert!(advice.price_history.is_some());
        assert!(advice.missing.is_empty());
    }

    #[test]
    fn a_new_low_is_recognised() {
        let advice = Case::souls_fan().low(2499).advise(&souls(50));
        assert!(
            factor(&advice, Signal::PriceHistory)
                .detail
                .contains("lowest recorded so far")
        );
    }

    #[test]
    fn full_price_after_deep_past_discounts_means_wait() {
        let advice = Case::souls_fan().low(1599).advise(&souls(0));
        assert_eq!(advice.verdict, Verdict::WaitForSale);
        let history = factor(&advice, Signal::PriceHistory);
        assert_eq!(history.direction, Direction::Against);
        assert!(history.detail.starts_with("Has been 60% cheaper"));
    }

    #[test]
    fn a_shallow_discount_that_has_been_beaten_is_not_a_good_price() {
        let mut app = souls(35);
        app.reviews = Some(ReviewSummary {
            positive: 700,
            negative: 300,
            label: None,
        });
        // With reviews on the edge of "Mixed" the game is neither wanted
        // outright nor a sure thing, so only a good price could make this
        // a "buy now", and the price has been far lower.
        let case = Case::souls_fan().low(999);
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::Consider);
        assert!(
            factor(&advice, Signal::PriceHistory)
                .detail
                .starts_with("Discounted now, but")
        );
    }

    #[test]
    fn a_near_sale_argues_for_waiting_when_not_discounted() {
        let mut case = Case::souls_fan();
        case.now = NOW;
        let advice = case.advise(&souls(0));
        assert_eq!(advice.verdict, Verdict::WaitForSale);
        let timing = factor(&advice, Signal::SaleTiming);
        assert_eq!(timing.direction, Direction::Against);
        assert!(timing.detail.contains("Steam Winter Sale"));
        assert!(timing.detail.contains("estimated"));
        let sale = advice.next_major_sale.unwrap();
        assert_eq!((sale.days_until, sale.is_estimate), (18, true));

        // Already discounted: the sale is no reason to wait.
        let discounted = case.advise(&souls(50));
        assert_eq!(discounted.verdict, Verdict::BuyNow);
        assert!(
            discounted
                .factors
                .iter()
                .all(|f| f.signal != Signal::SaleTiming)
        );
    }

    #[test]
    fn a_strong_fit_at_full_price_with_no_sale_near_is_still_buy_now() {
        let advice = Case::souls_fan().advise(&souls(0));
        assert_eq!(advice.verdict, Verdict::BuyNow);
        assert_eq!(
            factor(&advice, Signal::Price).detail,
            "Not discounted: costs 39.99 USD."
        );
        assert!(advice.next_major_sale.is_some());
    }

    #[test]
    fn inside_a_sale_window_the_discount_is_put_in_context() {
        let mut case = Case::souls_fan();
        case.now = NOW + 25 * DAY;
        let advice = case.advise(&souls(50));
        let timing = factor(&advice, Signal::SaleTiming);
        assert_eq!(timing.direction, Direction::For);
        assert!(
            timing
                .detail
                .contains("inside the estimated Steam Winter Sale window")
        );
        // No discount a week into the estimated window: the calendar is
        // not taken as proof of a sale price, and nothing is promised.
        let undiscounted = case.advise(&souls(0));
        let timing = factor(&undiscounted, Signal::SaleTiming);
        assert_eq!(timing.direction, Direction::Neutral);
        assert!(timing.detail.contains("shows no discount"));
    }

    #[test]
    fn the_verdict_does_not_flip_at_the_estimated_start_of_a_sale() {
        // Winter 2026 is estimated to start on 17 December at 18:00 UTC,
        // give or take four days. The day before, the hour after and two
        // days later nobody can tell whether it has begun, so the advice
        // for an undiscounted game stays "wait".
        let mut case = Case::souls_fan();
        for offset_hours in [17 * 24 + 12, 18 * 24 + 1, 18 * 24 + 19, 20 * 24] {
            case.now = NOW + offset_hours * 3600;
            let advice = case.advise(&souls(0));
            assert_eq!(advice.verdict, Verdict::WaitForSale, "+{offset_hours} h");
            let timing = factor(&advice, Signal::SaleTiming);
            assert_eq!(timing.direction, Direction::Against);
            assert!(timing.detail.contains("may or may not have started"));
            assert_eq!(
                advice
                    .factors
                    .iter()
                    .filter(|f| f.signal == Signal::SaleTiming)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn a_poor_fit_is_skip_even_when_cheap_and_loved() {
        let mut app = store_app(60, "Visual Novel", &["Visual Novel", "Dating Sim"]);
        app.price = Some(price("USD", 1999, 80));
        let case = Case::souls_fan().remember(
            "mem_dislike",
            Rule::Taste {
                subject: "visual novels".into(),
                sentiment: Sentiment::Dislike,
            },
        );
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::Skip);
        let taste = factor(&advice, Signal::TasteMatch);
        assert_eq!(taste.direction, Direction::Against);
        assert!(
            taste
                .detail
                .contains("has Visual Novel, which you tend to avoid")
        );
        let memory = factor(&advice, Signal::Memory);
        assert_eq!(memory.memory_id, Some(MemoryId("mem_dislike".into())));
    }

    #[test]
    fn poor_reception_is_skip_even_for_a_strong_fit() {
        let mut app = souls(75);
        app.reviews = Some(ReviewSummary {
            positive: 300,
            negative: 700,
            label: Some("Mostly Negative".into()),
        });
        let advice = Case::souls_fan().advise(&app);
        assert_eq!(advice.verdict, Verdict::Skip);
        let reviews = factor(&advice, Signal::Reviews);
        assert_eq!((reviews.direction, reviews.weight), (Direction::Against, 3));
        assert_eq!(
            reviews.detail,
            "30% of 1,000 user reviews are positive (Mostly Negative)."
        );
    }

    #[test]
    fn worsening_recent_reviews_are_a_warning() {
        let mut app = souls(50);
        app.recent_reviews = Some(ReviewSummary {
            positive: 120,
            negative: 180,
            label: None,
        });
        let advice = Case::souls_fan().advise(&app);
        let recent = factor(&advice, Signal::RecentReviews);
        assert_eq!((recent.direction, recent.weight), (Direction::Against, 2));
        assert_eq!(
            recent.detail,
            "Recent reviews are 40% positive (of 300), below the overall 90%."
        );
    }

    #[test]
    fn a_middling_fit_is_only_worth_considering() {
        let mut app = store_app(61, "Farm", FARM);
        app.price = Some(price("USD", 1999, 60));
        let advice = Case::souls_fan().advise(&app);
        assert_eq!(advice.verdict, Verdict::Consider);
        let taste = factor(&advice, Signal::TasteMatch);
        assert_eq!(taste.direction, Direction::Neutral);
        assert!(taste.detail.contains("shares few traits"));
    }

    #[test]
    fn a_private_library_gives_review_and_price_based_advice() {
        let case = Case::stranger().low(1999);
        let advice = case.advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::BuyNow);
        assert_eq!(advice.confidence, Confidence::Low);
        assert!(advice.taste.is_none());
        assert!(
            advice
                .factors
                .iter()
                .all(|f| f.signal != Signal::TasteMatch)
        );
        assert_eq!(
            advice.missing,
            ["Play history: your Steam library is private, so the taste fit could not be judged."]
        );
        // Without a reason to buy now, an unknown fit is only "consider".
        let full_price = Case::stranger().advise(&souls(0));
        assert_eq!(full_price.verdict, Verdict::Consider);
        assert_eq!(full_price.confidence, Confidence::Low);
    }

    #[test]
    fn missing_data_is_listed() {
        let mut app = store_app(62, "Bare", &[]);
        app.reviews = None;
        app.price = None;
        let mut case = Case::souls_fan();
        case.history = None;
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::Consider);
        assert_eq!(advice.confidence, Confidence::Low);
        assert_eq!(
            advice.missing,
            [
                "User reviews for this game.",
                "Tags and genres for this game, so the taste fit could not be judged.",
                "Current price: the store lists none for your region.",
            ]
        );
    }

    #[test]
    fn a_tracker_without_usable_prices_is_reported() {
        let mut case = Case::souls_fan().low(100);
        case.history
            .as_mut()
            .unwrap()
            .steam_low
            .as_mut()
            .unwrap()
            .currency = "EUR".into();
        let advice = case.advise(&souls(0));
        assert!(advice.missing[0].starts_with("Price history in USD"));
        assert!(
            advice
                .factors
                .iter()
                .all(|f| f.signal != Signal::PriceHistory)
        );

        let taste = TasteModel::build(&[], &[], &[], QUIET);
        let app = souls(0);
        let mut input = AdviceInput {
            app: &app,
            owned: None,
            on_wishlist: true,
            owns_base_game: None,
            taste: &taste,
            library: LibraryAccess::Unavailable,
            memories: &[],
            price_history: PriceHistoryStatus::Unavailable,
            now: QUIET,
        };
        let down = advise(&input);
        assert!(
            down.missing
                .iter()
                .any(|m| m.contains("could not be reached"))
        );
        assert!(
            down.missing
                .iter()
                .any(|m| m.contains("could not be loaded"))
        );
        assert!(down.game.on_wishlist);
        input.price_history = PriceHistoryStatus::Unknown;
        assert!(
            advise(&input)
                .missing
                .iter()
                .any(|m| m.contains("no record"))
        );
    }

    #[test]
    fn a_foreign_currency_budget_is_listed_as_missing() {
        let case = Case::souls_fan().remember(
            "mem_budget",
            Rule::Budget {
                max_price_cents: 100,
                currency: "EUR".into(),
            },
        );
        let advice = case.advise(&souls(50));
        assert_eq!(
            advice.verdict,
            Verdict::BuyNow,
            "the budget cannot be compared"
        );
        assert!(advice.missing.iter().any(|m| m.contains("EUR")));
    }

    #[test]
    fn similar_unplayed_games_speak_against_buying() {
        let mut case = Case::souls_fan();
        for id in 20..23 {
            let name = format!("Unplayed {id}");
            case.owned.push(owned(id, &name, 0));
            case.apps.push(store_app(id, &name, SOULS));
        }
        let advice = case.advise(&souls(50));
        let backlog = factor(&advice, Signal::Backlog);
        assert_eq!((backlog.direction, backlog.weight), (Direction::Against, 2));
        assert_eq!(
            backlog.detail,
            "You already own several similar games you have not played: Unplayed 20, Unplayed 21, Unplayed 22."
        );
        assert_eq!(advice.taste.unwrap().similar_in_backlog.len(), 3);
    }

    #[test]
    fn early_access_and_dlc_are_mentioned() {
        let mut app = souls(50);
        app.release.early_access = true;
        app.kind = AppKind::Dlc;
        app.parent_app = Some(AppId(1));
        let advice = Case::souls_fan().advise(&app);
        assert!(
            advice
                .factors
                .iter()
                .any(|f| f.detail.starts_with("In Early Access"))
        );
        assert!(
            advice
                .factors
                .iter()
                .any(|f| f.detail == "This is DLC and needs its base game.")
        );
    }

    #[test]
    fn saved_preferences_and_feedback_appear_as_factors() {
        let case = Case::souls_fan()
            .remember(
                "mem_love",
                Rule::Taste {
                    subject: "difficult".into(),
                    sentiment: Sentiment::Love,
                },
            )
            .remember(
                "mem_loved",
                Rule::GameFeedback {
                    app_id: AppId(50),
                    name: "Ember".into(),
                    verdict: GameVerdict::Loved,
                },
            );
        let advice = case.advise(&souls(50));
        let details: Vec<&str> = advice
            .factors
            .iter()
            .filter(|f| f.signal == Signal::Memory)
            .map(|f| f.detail.as_str())
            .collect();
        assert_eq!(
            details,
            [
                "You told us you love Difficult (saved preference).",
                "You told us you loved this game.",
            ]
        );
    }

    #[test]
    fn nothing_panics_on_degenerate_store_data() {
        let mut app = store_app(70, "", &[]);
        app.price = Some(price("", 0, 0));
        app.reviews = Some(ReviewSummary {
            positive: 0,
            negative: 0,
            label: None,
        });
        let mut case = Case::souls_fan().low(0);
        case.now = i64::MAX;
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::Consider);
        app.price = Some(Price {
            currency: "USD".into(),
            initial_cents: u64::MAX,
            final_cents: u64::MAX,
            discount_percent: 200,
            discount_ends_at: Some(i64::MIN),
        });
        let _ = Case::souls_fan().low(u64::MAX).advise(&app);
    }
}
