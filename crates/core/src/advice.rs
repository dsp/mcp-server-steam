//! Buy advice for one game.
//!
//! # How the verdict is reached
//!
//! **Decisive checks**, in order; the first that applies ends the
//! analysis:
//!
//! 1. the user owns the game → `AlreadyOwned`;
//! 2. it is not a game or DLC (a soundtrack, a tool, a demo) →
//!    `NoAdvice`: what it is, and nothing more. No taste fit is computed;
//! 3. it is not released → `NotReleased`;
//! 4. it is free → `Free`;
//! 5. a memory hard-blocks it (an avoided trait, "not interested"), or a
//!    platform or minimum-review rule is demonstrably broken → `Skip`,
//!    with the memory as a weight-3 factor;
//! 6. the store says it is not sold in the user's country, or that it
//!    has been delisted → `NoAdvice`, in those words;
//! 7. it is released, not free and the store, asked just now, lists no
//!    price for the user's region → `NoAdvice`: there is nothing to buy.
//!
//! A price that is missing because the store could not be reached is none
//! of these. It is *unknown*: the game is weighed without its price, the
//! advice says so, and it never says `BuyNow` or `WaitForSale`.
//!
//! **Otherwise** three judgements are formed from the factors:
//!
//! - *fit*: strong (taste fit ≥ 80), good (≥ 65), middling, poor (< 40),
//!   or unknown when the taste model is unusable, the game has no tags or
//!   its tags are too generic to carry a judgement;
//! - *reception*: good (≥ 80% positive of at least 50 reviews), mixed,
//!   poor (< 50%), or unknown with fewer than 50 reviews;
//! - *price*: **good** when it is at or within 5% of the lowest recorded
//!   price, or discounted by a third or more with no record of a clearly
//!   lower price; **likely to improve** when it is undiscounted and has
//!   been at least 30% cheaper, or when it is undiscounted and a seasonal
//!   sale is estimated to start within 30 days or may just have started.
//!
//! and combined, first match wins:
//!
//! | Situation                                               | Verdict       |
//! |---------------------------------------------------------|---------------|
//! | poor fit or poor reception                              | `Skip`        |
//! | over budget or under the minimum discount, out of reach | `Skip`        |
//! | over budget or under the minimum discount               | `WaitForSale` |
//! | wanted, price likely to improve                         | `WaitForSale` |
//! | proven fit, wanted, good price                          | `BuyNow`      |
//! | strong fit, good reception, nothing suggests waiting    | `BuyNow`      |
//! | anything else                                           | `Consider`    |
//!
//! "Wanted" means a good or strong fit without mixed reception, or, when
//! the fit is unknown, good reception: someone asking about a specific
//! game is presumably interested in it. "Proven fit" means a good or
//! strong fit and at least medium confidence: without real evidence that
//! the game suits this user the engine never says `BuyNow`. A spending
//! rule is "out of reach" when price history shows the game has never
//! cost less than twice the price the rule asks for. DLC whose base game
//! the user does not own is capped at `Consider`.
//!
//! A recorded low of zero, or below 5% of the regular price, is a
//! giveaway or a pricing error: it is mentioned and otherwise ignored.
//!
//! **Confidence** counts evidence: a usable taste judgement is worth two
//! points, at least 500 reviews one, price history one. Four points are
//! `High`, three `Medium`, fewer `Low`. Without knowing the user's taste
//! the advice is therefore never better than `Low`. Confidence is then
//! lowered one step when ownership could not be checked (private or
//! unavailable library), when a saved rule could not be checked, and when
//! the store page is an older copy.
//!
//! # Older copies of the store page
//!
//! When the store cannot be reached, the page may be a copy from earlier
//! ([`AdviceInput::stale_as_of`]). Its price is then the price at that
//! time: the advice names the age, never says `BuyNow` on it, and lists
//! it under `missing`.
//!
//! # Missing data is unknown
//!
//! When the library cannot be read, the advice never says the user does
//! not own the game: `missing` leads with "Ownership could not be
//! checked". A saved rule whose fact is missing (no Steam Deck rating,
//! no reviews) is listed as a neutral factor with its memory and in
//! `missing`; it never decides the verdict.

use crate::constraints::{ConstraintKind, Constraints, Evaluation, Unverified, Violation};
use crate::memory::{GameVerdict, Memory, Sentiment};
use crate::model::{
    AppKind, Availability, OwnedGame, Price, PriceHistory, PricePoint, StoreApp, UnixSeconds,
};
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

/// A recorded low below this share of the regular price is a giveaway or
/// a pricing error, not a price to wait for: 5%, as discounts beyond 95%
/// are practically never sales.
const PLAUSIBLE_LOW_SHARE: u64 = 20;

/// A spending rule is out of reach when the game has never cost less
/// than this many times the price the rule asks for.
const OUT_OF_REACH_FACTOR: u64 = 2;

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
    /// The server has no Steam Web API key, so no library can be read.
    NoKey,
    /// The lookup failed for another reason.
    Unavailable,
}

/// Why nothing about the account is known on a server without a Steam
/// Web API key, as the answers word it. It names the setting, so the
/// reader knows what to change.
pub const NO_KEY: &str = "no Steam Web API key is set (STEAM_API_KEY)";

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
    /// Set when the store could not be reached and `app` is an older
    /// copy of the page: when that copy was fetched.
    pub stale_as_of: Option<UnixSeconds>,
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
    /// The lowest plausible recorded price in the store's currency.
    recorded_low: Option<u64>,
    /// A budget or minimum-discount memory the current price breaks.
    over_spending_rule: Option<SpendingMiss>,
}

/// How far the current price is from what a spending rule asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpendingMiss {
    /// A sale could get there.
    Reachable,
    /// The game has never been close to the asked price.
    OutOfReach,
}

/// Whether, and how, an app can be bought. Every "is there a price"
/// decision of the advice goes through [`offer`].
enum Offer<'a> {
    Priced(&'a Price),
    Free,
    Unreleased,
    /// The store says it does not sell the app in the user's country.
    NotSoldInCountry,
    /// The store says the page is hidden or the app was delisted.
    Delisted,
    /// Released, not free, and the store, asked just now, lists no price
    /// for the region.
    NoPriceListed,
    /// The price is not known: the store could not be reached and the
    /// copy of the page at hand is too old to quote a price from.
    PriceUnknown,
}

fn offer(app: &StoreApp, stale: bool) -> Offer<'_> {
    if app.release.coming_soon {
        return Offer::Unreleased;
    }
    if app.is_free {
        return Offer::Free;
    }
    match (app.availability, &app.price) {
        (Availability::NotSoldInCountry, _) => Offer::NotSoldInCountry,
        (Availability::Delisted, _) => Offer::Delisted,
        (Availability::Available, Some(price)) => Offer::Priced(price),
        (Availability::Available, None) if stale => Offer::PriceUnknown,
        (Availability::Available, None) => Offer::NoPriceListed,
    }
}

/// What a non-game app is, for a sentence; `None` for games and DLC.
fn other_kind(kind: AppKind) -> Option<&'static str> {
    match kind {
        AppKind::Game | AppKind::Dlc => None,
        AppKind::Demo => Some("a demo"),
        AppKind::Soundtrack => Some("a soundtrack"),
        AppKind::Software => Some("software"),
        AppKind::Other => Some("neither a game nor DLC (for example a video or a tool)"),
    }
}

fn lower(confidence: Confidence) -> Confidence {
    match confidence {
        Confidence::High => Confidence::Medium,
        Confidence::Medium | Confidence::Low => Confidence::Low,
    }
}

/// Advises on buying one game now.
pub fn advise(input: &AdviceInput<'_>) -> BuyAdvice {
    let mut weighing = Weighing::new(input);
    weighing.ownership_caveat();
    let (mut verdict, mut confidence) = match weighing.decisive() {
        Some(verdict) => (verdict, Confidence::High),
        None => weighing.weigh(),
    };
    let judged = !matches!(verdict, Verdict::AlreadyOwned | Verdict::NoAdvice);
    if judged && input.library != LibraryAccess::Available {
        confidence = lower(confidence);
        if verdict == Verdict::BuyNow && confidence < Confidence::Medium {
            verdict = Verdict::Consider;
        }
    }
    let (verdict, confidence) = weighing.older_copy(verdict, confidence);
    weighing.finish(verdict, confidence)
}

impl<'a> Weighing<'a> {
    fn new(input: &'a AdviceInput<'a>) -> Self {
        let constraints = Constraints::compile(input.memories, input.now);
        Weighing {
            input,
            // Never reported for things that are not games: the analysis
            // stops before the fit is looked at (see `decisive`).
            fit: input.taste.score(input.app),
            rules: constraints.evaluate(input.app, input.owned.is_some()),
            outlook: sales::outlook(input.now),
            factors: Vec::new(),
            missing: Vec::new(),
            evidence: 0,
            price_is_good: false,
            price_will_improve: false,
            recorded_low: None,
            over_spending_rule: None,
        }
    }

    /// Says up front when ownership could not be checked. The advice then
    /// never claims the user does not own the game.
    fn ownership_caveat(&mut self) {
        let why = match self.input.library {
            LibraryAccess::Available => return,
            LibraryAccess::Private => "your Steam library is private",
            LibraryAccess::NoKey => NO_KEY,
            LibraryAccess::Unavailable => "the Steam library could not be loaded",
        };
        self.missing.push(format!(
            "Ownership could not be checked: {why}, so you may already own this game."
        ));
    }

    fn is_stale(&self) -> bool {
        self.input.stale_as_of.is_some()
    }

    /// What an older copy of the store page does to a verdict: it is
    /// named with its age, it never carries a "buy now", and the advice
    /// is less sure for it. A verdict that does not rest on the price
    /// (owned, free, not released, no advice, skip) stands.
    fn older_copy(&mut self, verdict: Verdict, confidence: Confidence) -> (Verdict, Confidence) {
        let Some(as_of) = self.input.stale_as_of else {
            return (verdict, confidence);
        };
        let age = text::age(self.input.now.saturating_sub(as_of));
        self.missing.push(format!(
            "Current store data: Steam could not be reached, so this rests on store data from {age} ago; the price and discount may have changed."
        ));
        let priced = matches!(
            verdict,
            Verdict::BuyNow | Verdict::WaitForSale | Verdict::Consider | Verdict::Skip
        );
        if !priced {
            return (verdict, confidence);
        }
        let verdict = if verdict == Verdict::BuyNow {
            let detail = format!(
                "The price is from {age} ago and could not be confirmed; check the store page before buying."
            );
            self.add(Signal::Price, Direction::Neutral, 2, detail);
            Verdict::Consider
        } else {
            verdict
        };
        (verdict, lower(confidence))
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
                format!(
                    "have played it for {}",
                    text::hours(hours(game.playtime_minutes))
                )
            };
            let detail = format!("You already own this game and {played}.");
            self.add(Signal::Ownership, Direction::Neutral, 3, detail);
            return Some(Verdict::AlreadyOwned);
        }
        if let Some(kind) = other_kind(app.kind) {
            let detail = format!(
                "This is {kind}, not a game: no purchase advice or taste fit is given for it."
            );
            self.add(Signal::Release, Direction::Neutral, 3, detail);
            return Some(Verdict::NoAdvice);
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
        if self.blocking_memories() {
            return Some(Verdict::Skip);
        }
        let (detail, missing) = match offer(app, self.is_stale()) {
            Offer::NotSoldInCountry => (
                "Not sold in your country: Steam lists this game but does not offer it in your store region. There is nothing to advise on buying.",
                "Current price: the game is not sold in your country.",
            ),
            Offer::Delisted => (
                "No longer sold on Steam: the store page is hidden or the game has been delisted. There is nothing to advise on buying.",
                "Current price: the game is no longer sold on Steam.",
            ),
            Offer::NoPriceListed => (
                "No price is listed for your store region: the game appears not to be sold there, or it has been delisted. There is nothing to advise on buying.",
                "Current price: the store lists none for your region.",
            ),
            Offer::Priced(_) | Offer::Free | Offer::Unreleased | Offer::PriceUnknown => {
                return None;
            }
        };
        self.add(Signal::Price, Direction::Against, 3, detail.to_owned());
        self.missing.push(missing.to_owned());
        Some(Verdict::NoAdvice)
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
        let price_unknown = match offer(self.input.app, self.is_stale()) {
            Offer::Priced(price) => {
                let price = price.clone();
                self.current_offer(&price);
                self.price_history(&price);
                self.sale_timing(&price);
                self.spending_rules();
                false
            }
            Offer::PriceUnknown => {
                let detail = "The current price is unknown: Steam could not be reached and the last price on record is too old to quote.".to_owned();
                self.add(Signal::Price, Direction::Neutral, 2, detail);
                self.missing.push(
                    "Current price: unknown, because Steam could not be reached. Ask again later for advice that includes the price."
                        .to_owned(),
                );
                true
            }
            _ => false,
        };
        self.backlog();
        self.circumstances();
        let confidence = match self.evidence {
            4.. => Confidence::High,
            3 => Confidence::Medium,
            _ => Confidence::Low,
        };
        let mut verdict = self.verdict(fit, reception, confidence);
        // Without the price there is no saying "buy now" or "wait for a
        // sale": both are statements about the price.
        if price_unknown && matches!(verdict, Verdict::BuyNow | Verdict::WaitForSale) {
            verdict = Verdict::Consider;
        }
        // DLC is worth nothing without its base game.
        let needs_base = self.input.app.kind == AppKind::Dlc
            && self.input.owns_base_game == Some(false)
            && matches!(verdict, Verdict::BuyNow | Verdict::WaitForSale);
        if needs_base {
            verdict = Verdict::Consider;
        }
        // A rule that could not be checked never decides the verdict, but
        // the advice is one step less sure for it.
        let unchecked = self.unchecked_rules();
        (
            verdict,
            if unchecked {
                lower(confidence)
            } else {
                confidence
            },
        )
    }

    fn verdict(&self, fit: Fit, reception: Reception, confidence: Confidence) -> Verdict {
        if fit == Fit::Poor || reception == Reception::Poor {
            return Verdict::Skip;
        }
        match self.over_spending_rule {
            Some(SpendingMiss::OutOfReach) => return Verdict::Skip,
            Some(SpendingMiss::Reachable) => return Verdict::WaitForSale,
            None => {}
        }
        let wanted = match fit {
            Fit::Strong | Fit::Good => reception != Reception::Mixed,
            Fit::Unknown => reception == Reception::Good,
            Fit::Middling | Fit::Poor => false,
        };
        // "Buy now" is a strong statement: it needs real evidence that
        // the game suits this user, not just good reviews and a discount.
        let proven = matches!(fit, Fit::Strong | Fit::Good) && confidence >= Confidence::Medium;
        let sure_thing = fit == Fit::Strong && reception == Reception::Good;
        if wanted && self.price_will_improve {
            Verdict::WaitForSale
        } else if proven
            && ((wanted && self.price_is_good) || (sure_thing && !self.price_will_improve))
        {
            Verdict::BuyNow
        } else {
            Verdict::Consider
        }
    }

    /// Lists every saved rule that could not be checked for this game as
    /// a neutral factor naming its memory, and in `missing`. Returns
    /// whether there was one.
    fn unchecked_rules(&mut self) -> bool {
        let open: Vec<Unverified> = self.rules.unverified.clone();
        for rule in &open {
            let signal = match rule.kind {
                ConstraintKind::Platform => Signal::Platform,
                ConstraintKind::MinReviewScore => Signal::Reviews,
                ConstraintKind::Budget | ConstraintKind::MinDiscount => Signal::Memory,
            };
            self.factors.push(Factor {
                signal,
                direction: Direction::Neutral,
                weight: 1,
                detail: rule.reason.clone(),
                memory_id: Some(rule.memory_id.clone()),
            });
            let listed = format!("A saved rule was not checked: {}", rule.reason);
            if !self.missing.contains(&listed) {
                self.missing.push(listed);
            }
        }
        !open.is_empty()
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
            self.missing.push(match self.input.library {
                LibraryAccess::Private => {
                    "Play history: your Steam library is private, so the taste fit could not be judged."
                        .to_owned()
                }
                LibraryAccess::NoKey => {
                    format!("Play history: {NO_KEY}, so the taste fit could not be judged.")
                }
                LibraryAccess::Unavailable => {
                    "Play history: the Steam library could not be loaded, so the taste fit could not be judged."
                        .to_owned()
                }
                LibraryAccess::Available => {
                    "Play history: too few played games to judge the taste fit.".to_owned()
                }
            });
            return Fit::Unknown;
        }
        if !self.fit.known {
            self.missing.push(
                "Tags and genres for this game, so the taste fit could not be judged.".to_owned(),
            );
            return Fit::Unknown;
        }
        if self.fit.thin {
            self.missing.push(
                "Distinctive tags for this game: it is described only by a few or very common ones, so the taste fit could not be judged."
                    .to_owned(),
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
            .map(|game| {
                format!(
                    "; closest to {} ({})",
                    game.name,
                    text::hours(game.playtime_hours)
                )
            })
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
        let comparable: Vec<&PricePoint> =
            lows.into_iter().flatten().filter(same_currency).collect();
        if comparable.is_empty() {
            self.missing.push(format!(
                "Price history in {}: the price tracker has no prices in the store's currency.",
                price.currency
            ));
            return;
        }
        // A low of zero, or of a few percent of the regular price, is a
        // giveaway or a pricing error. Nobody should wait for it.
        let plausible = |low: &&PricePoint| {
            low.cents > 0 && low.cents.saturating_mul(PLAUSIBLE_LOW_SHARE) >= price.initial_cents
        };
        let Some(low) = comparable.iter().copied().find(plausible) else {
            let odd = comparable[0];
            let detail = format!(
                "The price tracker records a low of {}, which looks like a giveaway or a pricing error; it is not treated as a price to wait for.",
                money(odd.cents, &odd.currency)
            );
            self.add(Signal::PriceHistory, Direction::Neutral, 1, detail);
            self.missing.push(
                "Price history: the only recorded low is a giveaway or pricing error, so past sale prices are unknown."
                    .to_owned(),
            );
            return;
        };
        self.evidence += 1;
        self.recorded_low = Some(low.cents);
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
            self.price_will_improve = true;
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
            // Out of reach: the game has never cost anywhere near the
            // price this rule asks for.
            let reach = match (violation.target_price_cents, self.recorded_low) {
                (Some(target), Some(low)) if low > target.saturating_mul(OUT_OF_REACH_FACTOR) => {
                    SpendingMiss::OutOfReach
                }
                _ => SpendingMiss::Reachable,
            };
            let target = violation
                .target_price_cents
                .zip(currency)
                .map(|(cents, currency)| match (reach, self.recorded_low) {
                    (SpendingMiss::OutOfReach, Some(low)) => format!(
                        " That needs {} or less, and the lowest recorded price is {}: out of reach for now.",
                        money(cents, currency),
                        money(low, currency)
                    ),
                    _ => format!(" Wait for {} or less.", money(cents, currency)),
                })
                .unwrap_or_default();
            if self.over_spending_rule != Some(SpendingMiss::OutOfReach) {
                self.over_spending_rule = Some(reach);
            }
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
                3,
                "This is DLC and you do not own the base game it needs, so it is at most worth considering together with the base game.",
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
        game.stale_as_of = input.stale_as_of;
        // Most important first; equal weights keep the order of analysis.
        self.factors
            .sort_by_key(|factor| std::cmp::Reverse(factor.weight));
        let taste: Option<TasteMatch> = (input.taste.is_usable()
            && other_kind(input.app.kind).is_none())
        .then(|| input.taste.taste_match(input.app));
        let buyable = !matches!(
            verdict,
            Verdict::AlreadyOwned | Verdict::Free | Verdict::NotReleased | Verdict::NoAdvice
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
        /// Set when the page under advice is an older copy.
        stale_as_of: Option<UnixSeconds>,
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
                stale_as_of: None,
            }
        }

        /// The store cannot be reached; the page is a copy this old.
        fn stale(mut self, age: i64) -> Self {
            self.stale_as_of = Some(self.now - age);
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
                stale_as_of: self.stale_as_of,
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
        let mut one_hour = Case::souls_fan();
        one_hour.owned[0].playtime_minutes = 60;
        assert_eq!(
            one_hour.advise(&one_hour.apps[0]).factors[0].detail,
            "You already own this game and have played it for 1 hour."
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
    fn a_broken_platform_rule_means_skip() {
        let case = Case::souls_fan().remember(
            "mem_deck",
            Rule::Platform {
                require: PlatformRequirement::DeckVerified,
            },
        );
        let mut app = souls(75);
        app.deck = Some(crate::model::DeckCompat::Unsupported);
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::Skip);
        assert_eq!(advice.confidence, Confidence::High);
        let platform = factor(&advice, Signal::Platform);
        assert_eq!(platform.weight, 3);
        assert_eq!(platform.memory_id, Some(MemoryId("mem_deck".into())));
        assert!(platform.detail.starts_with("Rated Unsupported"));
    }

    #[test]
    fn a_rule_that_could_not_be_checked_never_decides_the_verdict() {
        // Valve has not rated the game for the Deck, and it has no
        // reviews: neither saved rule can be checked.
        let rules = |case: Case| {
            case.remember(
                "mem_deck",
                Rule::Platform {
                    require: PlatformRequirement::DeckPlayable,
                },
            )
            .remember("mem_reviews", Rule::MinReviewScore { percent: 80 })
        };
        let plain = Case::souls_fan().low(1950).advise(&souls(50));
        assert_eq!(
            (plain.verdict, plain.confidence),
            (Verdict::BuyNow, Confidence::High)
        );

        let advice = rules(Case::souls_fan().low(1950)).advise(&souls(50));
        assert_eq!(
            advice.verdict,
            Verdict::BuyNow,
            "same verdict as without the rule"
        );
        assert_eq!(advice.confidence, Confidence::Medium, "but less sure");
        let platform = factor(&advice, Signal::Platform);
        assert_eq!(
            (platform.direction, platform.weight),
            (Direction::Neutral, 1)
        );
        assert_eq!(platform.memory_id, Some(MemoryId("mem_deck".into())));
        assert_eq!(
            platform.detail,
            "Steam Deck compatibility is not rated, so your requirement of Playable or better could not be checked."
        );
        assert_eq!(
            advice.missing,
            [format!("A saved rule was not checked: {}", platform.detail)]
        );

        let mut unreviewed = souls(50);
        unreviewed.reviews = None;
        unreviewed.deck = Some(crate::model::DeckCompat::Verified);
        let advice = rules(Case::souls_fan().low(1950)).advise(&unreviewed);
        assert_ne!(advice.verdict, Verdict::Skip);
        let reviews = advice
            .factors
            .iter()
            .find(|f| f.memory_id == Some(MemoryId("mem_reviews".into())))
            .unwrap();
        assert_eq!(reviews.direction, Direction::Neutral);
        assert!(advice.missing.iter().any(|m| m.contains("no user reviews")));
    }

    #[test]
    fn things_that_are_not_games_get_no_verdict_and_no_taste_fit() {
        for (kind, named) in [
            (AppKind::Soundtrack, "a soundtrack"),
            (AppKind::Software, "software"),
            (AppKind::Demo, "a demo"),
            (AppKind::Other, "neither a game nor DLC"),
        ] {
            let mut app = souls(50);
            app.kind = kind;
            let advice = Case::souls_fan().low(1950).advise(&app);
            assert_eq!(advice.verdict, Verdict::NoAdvice, "{kind:?}");
            assert_eq!(advice.factors.len(), 1);
            assert!(advice.factors[0].detail.contains(named), "{kind:?}");
            assert!(advice.taste.is_none() && advice.next_major_sale.is_none());
            assert!(
                advice
                    .factors
                    .iter()
                    .all(|f| f.signal != Signal::TasteMatch)
            );
        }
    }

    #[test]
    fn a_released_game_without_a_price_is_not_sold_here() {
        let mut app = souls(0);
        app.price = None;
        let advice = Case::souls_fan().advise(&app);
        assert_eq!(advice.verdict, Verdict::NoAdvice);
        let price = factor(&advice, Signal::Price);
        assert_eq!((price.direction, price.weight), (Direction::Against, 3));
        assert!(price.detail.contains("appears not to be sold"));
        assert!(price.detail.contains("delisted"));
        assert_eq!(advice.factors.len(), 1, "nothing else is weighed");
        assert!(advice.next_major_sale.is_none());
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
        // Good reviews at the lowest recorded price, but nothing is known
        // about this user's taste: that is worth considering, and no more.
        // (This used to be "buy now"; a purchase recommendation without
        // any evidence of fit was one of the defects fixed here.)
        assert_eq!(advice.verdict, Verdict::Consider);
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
            [
                "Ownership could not be checked: your Steam library is private, so you may already own this game.",
                "Play history: your Steam library is private, so the taste fit could not be judged."
            ]
        );
        // Without a reason to buy now, an unknown fit is only "consider".
        let full_price = Case::stranger().advise(&souls(0));
        assert_eq!(full_price.verdict, Verdict::Consider);
        assert_eq!(full_price.confidence, Confidence::Low);
    }

    #[test]
    fn without_a_key_the_advice_names_the_setting_that_is_missing() {
        let mut case = Case::stranger().low(1999);
        case.library = LibraryAccess::NoKey;
        let advice = case.advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::Consider);
        assert_eq!(advice.confidence, Confidence::Low);
        assert_eq!(
            advice.missing,
            [
                "Ownership could not be checked: no Steam Web API key is set (STEAM_API_KEY), so you may already own this game.",
                "Play history: no Steam Web API key is set (STEAM_API_KEY), so the taste fit could not be judged."
            ]
        );
        assert!(advice.game.owned.is_none());
        assert!(advice.taste.is_none());
    }

    #[test]
    fn an_unavailable_library_is_never_read_as_not_owning_the_game() {
        let mut case = Case::stranger().low(1999);
        case.library = LibraryAccess::Unavailable;
        let advice = case.advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::Consider);
        assert_eq!(advice.confidence, Confidence::Low);
        assert_eq!(
            advice.missing[0],
            "Ownership could not be checked: the Steam library could not be loaded, so you may already own this game."
        );
        assert!(advice.game.owned.is_none());
        let said: Vec<&str> = advice.factors.iter().map(|f| f.detail.as_str()).collect();
        assert!(
            !said
                .iter()
                .any(|d| d.contains("do not own") || d.contains("don't own")),
            "{said:?}"
        );
        // DLC: whether the base game is owned is unknown too.
        let mut dlc = souls(50);
        dlc.kind = AppKind::Dlc;
        dlc.parent_app = Some(AppId(1));
        let advice = case.advise(&dlc);
        assert!(
            advice
                .factors
                .iter()
                .any(|f| f.detail == "This is DLC and needs its base game.")
        );
    }

    #[test]
    fn buy_now_needs_a_proven_fit_and_at_least_medium_confidence() {
        // A strong fit, half price, but hardly any reviews and no price
        // history: two points of evidence, low confidence.
        let mut thin = souls(50);
        thin.reviews = Some(ReviewSummary {
            positive: 95,
            negative: 5,
            label: None,
        });
        let advice = Case::souls_fan().advise(&thin);
        assert_eq!(advice.confidence, Confidence::Low);
        assert_eq!(advice.verdict, Verdict::Consider);
        // With price history the same game is a medium-confidence buy.
        let advice = Case::souls_fan().low(1950).advise(&thin);
        assert_eq!(
            (advice.verdict, advice.confidence),
            (Verdict::BuyNow, Confidence::Medium)
        );
        // Generic tags only: no fit can be claimed, however good the deal.
        let mut generic = store_app(63, "Asset Flip", &["Action", "Indie", "Casual"]);
        generic.price = Some(price("USD", 1999, 75));
        let advice = Case::souls_fan().low(499).advise(&generic);
        assert_eq!(advice.verdict, Verdict::Consider);
        assert!(
            advice
                .factors
                .iter()
                .all(|f| f.signal != Signal::TasteMatch)
        );
        assert!(
            advice
                .missing
                .iter()
                .any(|m| m.starts_with("Distinctive tags"))
        );
    }

    #[test]
    fn dlc_without_the_base_game_is_at_most_worth_considering() {
        let mut dlc = souls(50);
        dlc.kind = AppKind::Dlc;
        dlc.parent_app = Some(AppId(999));
        let case = Case::souls_fan().low(1950);
        let taste = TasteModel::build(&case.owned, &case.apps, &case.memories, case.now);
        let advise_with = |app: &StoreApp, owns_base_game| {
            advise(&AdviceInput {
                app,
                owned: None,
                on_wishlist: false,
                owns_base_game,
                taste: &taste,
                library: LibraryAccess::Available,
                memories: &case.memories,
                price_history: PriceHistoryStatus::Available(case.history.as_ref().unwrap()),
                stale_as_of: None,
                now: case.now,
            })
        };
        let with_base = advise_with(&dlc, Some(true));
        assert_eq!(with_base.verdict, Verdict::BuyNow);
        let without = advise_with(&dlc, Some(false));
        assert_eq!(without.verdict, Verdict::Consider);
        let ownership = factor(&without, Signal::Ownership);
        assert_eq!(
            (ownership.direction, ownership.weight),
            (Direction::Against, 3)
        );
        assert!(ownership.detail.contains("do not own the base game"));
        assert_eq!(without.factors[0].weight, 3);
        // "Wait for a sale" would be just as misleading.
        let full_price = {
            let mut app = dlc.clone();
            app.price = Some(price("USD", 3999, 0));
            app
        };
        assert_eq!(
            advise_with(&full_price, Some(true)).verdict,
            Verdict::WaitForSale
        );
        assert_eq!(
            advise_with(&full_price, Some(false)).verdict,
            Verdict::Consider
        );
    }

    #[test]
    fn a_giveaway_low_is_mentioned_and_otherwise_ignored() {
        for cents in [0, 99] {
            let advice = Case::souls_fan().low(cents).advise(&souls(0));
            assert_eq!(
                advice.verdict,
                Verdict::BuyNow,
                "low of {cents}: nothing to wait for"
            );
            let history = factor(&advice, Signal::PriceHistory);
            assert_eq!((history.direction, history.weight), (Direction::Neutral, 1));
            assert!(history.detail.contains("giveaway or a pricing error"));
            assert!(!history.detail.contains("cheaper"));
            assert_eq!(advice.confidence, Confidence::Medium, "no usable history");
            assert!(
                advice
                    .missing
                    .iter()
                    .any(|m| m.starts_with("Price history"))
            );
        }
        // A plausible low next to the giveaway is used.
        let mut case = Case::souls_fan().low(0);
        case.history.as_mut().unwrap().all_time_low = Some(PricePoint {
            currency: "USD".into(),
            cents: 1599,
            discount_percent: 60,
            at: None,
            shop: "Elsewhere".into(),
        });
        let advice = case.advise(&souls(0));
        assert_eq!(advice.verdict, Verdict::WaitForSale);
        assert!(
            factor(&advice, Signal::PriceHistory)
                .detail
                .starts_with("Has been 60% cheaper")
        );
    }

    #[test]
    fn breaking_a_spending_rule_means_wait_whatever_the_fit() {
        // A middling fit over budget: without the rule this is
        // "consider"; with it, the answer is to wait, naming the memory.
        let mut farm = store_app(61, "Farm", FARM);
        farm.price = Some(price("USD", 3999, 50));
        let plain = Case::souls_fan().advise(&farm);
        assert_eq!(plain.verdict, Verdict::Consider);
        for (id, rule) in [
            ("mem_budget", budget(1500)),
            ("mem_min", Rule::MinDiscount { percent: 75 }),
        ] {
            let advice = Case::souls_fan().remember(id, rule).advise(&farm);
            assert_eq!(advice.verdict, Verdict::WaitForSale, "{id}");
            let memory = factor(&advice, Signal::Memory);
            assert_eq!(memory.memory_id, Some(MemoryId(id.into())));
            assert_eq!(memory.weight, 3);
            assert!(memory.detail.contains("Wait for"), "{}", memory.detail);
        }
        // Out of reach: it has never cost less than 19.50, and the budget
        // is 5.00.
        let hopeless = Case::souls_fan()
            .low(1950)
            .remember("mem_budget", budget(500))
            .advise(&souls(50));
        assert_eq!(hopeless.verdict, Verdict::Skip);
        let memory = factor(&hopeless, Signal::Memory);
        assert_eq!(memory.memory_id, Some(MemoryId("mem_budget".into())));
        assert_eq!(
            memory.detail,
            "Costs 19.99 USD, above your budget of 5.00 USD. That needs 5.00 USD or less, and the lowest recorded price is 19.50 USD: out of reach for now."
        );
        // Within reach of a past sale: wait.
        let reachable = Case::souls_fan()
            .low(1200)
            .remember("mem_budget", budget(1000))
            .advise(&souls(50));
        assert_eq!(reachable.verdict, Verdict::WaitForSale);
    }

    #[test]
    fn missing_data_is_listed() {
        let mut app = store_app(62, "Bare", &[]);
        app.reviews = None;
        app.price = None;
        let mut case = Case::souls_fan();
        case.history = None;
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::NoAdvice, "no price: not sold here");
        assert_eq!(
            advice.missing,
            ["Current price: the store lists none for your region."]
        );
        app.price = Some(price("USD", 1999, 0));
        let advice = case.advise(&app);
        assert_eq!(advice.verdict, Verdict::Consider);
        assert_eq!(advice.confidence, Confidence::Low);
        assert_eq!(
            advice.missing,
            [
                "User reviews for this game.",
                "Tags and genres for this game, so the taste fit could not be judged.",
                "Price history: no price tracker is configured.",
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
            stale_as_of: None,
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
        assert_eq!(
            advice.missing,
            [
                "Price history: no price tracker is configured.",
                "A saved rule was not checked: Priced in USD, so your budget in EUR could not be checked."
            ]
        );
        assert_eq!(advice.confidence, Confidence::Low, "one step less sure");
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
    fn a_game_not_sold_in_the_country_gets_no_purchase_verdict() {
        // A great fit at a record low: still nothing to buy here.
        let app = crate::testing::region_locked(souls(60));
        let advice = Case::souls_fan().low(1599).advise(&app);
        assert_eq!(advice.verdict, Verdict::NoAdvice);
        let price = factor(&advice, Signal::Price);
        assert!(
            price.detail.starts_with("Not sold in your country:"),
            "{}",
            price.detail
        );
        assert_eq!(
            advice.missing,
            ["Current price: the game is not sold in your country."]
        );
        assert_eq!(advice.game.availability, Availability::NotSoldInCountry);

        let gone = crate::testing::delisted(souls(60));
        let advice = Case::souls_fan().low(1599).advise(&gone);
        assert_eq!(advice.verdict, Verdict::NoAdvice);
        let price = factor(&advice, Signal::Price);
        assert!(
            price.detail.starts_with("No longer sold on Steam:"),
            "{}",
            price.detail
        );
        // Owning it is still the first thing said.
        let mut owner = Case::souls_fan();
        owner.owned.push(owned(50, "Ember", 30));
        assert_eq!(owner.advise(&gone).verdict, Verdict::AlreadyOwned);
    }

    #[test]
    fn an_older_copy_of_the_page_never_says_buy_now() {
        let fresh = Case::souls_fan().low(1999).advise(&souls(50));
        assert_eq!(fresh.verdict, Verdict::BuyNow);

        let advice = Case::souls_fan()
            .low(1999)
            .stale(3 * DAY)
            .advise(&souls(50));
        assert_eq!(advice.verdict, Verdict::Consider, "{advice:#?}");
        assert!(advice.confidence < fresh.confidence);
        assert!(
            advice.missing.contains(
                &"Current store data: Steam could not be reached, so this rests on store data from 3 days ago; the price and discount may have changed."
                    .to_owned()
            ),
            "{:?}",
            advice.missing
        );
        assert!(
            advice.factors.iter().any(|f| f.signal == Signal::Price
                && f.detail
                    == "The price is from 3 days ago and could not be confirmed; check the store page before buying."),
            "{:#?}",
            advice.factors
        );
    }

    #[test]
    fn a_price_that_is_too_old_to_quote_is_unknown_not_missing_from_the_store() {
        // The same page, fresh, means "the store lists no price": no
        // advice. As an older copy it means "we do not know the price".
        let mut app = souls(0);
        app.price = None;
        let fresh = Case::souls_fan().low(1999).advise(&app);
        assert_eq!(fresh.verdict, Verdict::NoAdvice);

        let advice = Case::souls_fan().low(1999).stale(2 * DAY).advise(&app);
        assert_eq!(advice.verdict, Verdict::Consider, "{advice:#?}");
        assert_ne!(advice.verdict, Verdict::Free);
        let price = factor(&advice, Signal::Price);
        assert!(
            price.detail.starts_with("The current price is unknown:"),
            "{}",
            price.detail
        );
        assert!(
            advice.missing.iter().any(
                |m| m.starts_with("Current price: unknown, because Steam could not be reached")
            ),
            "{:?}",
            advice.missing
        );
        // A free game stays free, and a region lock stays a region lock,
        // however old the copy.
        let mut free = souls(0);
        (free.is_free, free.price) = (true, None);
        let advice = Case::souls_fan().stale(2 * DAY).advise(&free);
        assert_eq!(advice.verdict, Verdict::Free);
        let locked = crate::testing::region_locked(app);
        let advice = Case::souls_fan().stale(2 * DAY).advise(&locked);
        assert_eq!(advice.verdict, Verdict::NoAdvice);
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

    #[test]
    fn a_token_discount_far_above_historic_low_stays_wait_for_sale() {
        let full = Case::souls_fan().low(500).advise(&souls(0));
        let token_discount = Case::souls_fan().low(500).advise(&souls(10));
        assert_eq!(full.verdict, Verdict::WaitForSale);
        assert_eq!(
            token_discount.verdict,
            Verdict::WaitForSale,
            "10% off must not flip WaitForSale into BuyNow when historic low is 75% off"
        );
    }
}
