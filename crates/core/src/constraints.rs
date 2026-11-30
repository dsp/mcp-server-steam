//! Constraint memories compiled into a checker.
//!
//! `Budget`, `MinDiscount`, `Platform` and `MinReviewScore` memories are
//! hard rules: a candidate that demonstrably breaks one is excluded, and
//! the exclusion names the memory responsible.
//!
//! What each rule applies to:
//!
//! - **Budget** and **minimum discount** are about spending, so they only
//!   apply to things that cost money now. A game the user owns, or a free
//!   game, never violates them.
//! - **Platform** and **minimum review score** are about the game itself,
//!   so they also apply to owned games ("what should I play on my Deck").
//!
//! # Missing data is unknown, never negative
//!
//! A rule is *violated* only by a fact that contradicts it. When the fact
//! a rule needs is missing, the rule is [`Unverified`]: it could not be
//! checked. An unverified rule never excludes a candidate and never
//! decides a verdict; callers say that it could not be checked, name the
//! memory and lower their confidence. This holds for every rule:
//!
//! - **Platform**: no Steam Deck rating (unrated by Valve, or the store
//!   page came without one), or no operating system listed at all.
//! - **Minimum review score**: no reviews.
//! - **Budget** and **minimum discount**: no price listed for something
//!   that is neither owned nor free, or (budget) a price in another
//!   currency than the budget's. No exchange rate is guessed; the
//!   currency case additionally produces a request-wide caveat.
//!
//! The review rule compares what the user sees: the percentage rounded
//! to a whole number, as the store shows it. 79.9% is "80%" on the store
//! page and satisfies a minimum of 80.
//!
//! Several live memories of one kind may exist (a temporary one saved
//! next to a lasting one): the most recently updated live one applies,
//! and once it expires the other applies again.

use crate::memory::{Memory, MemoryId, PlatformRequirement, Rule};
use crate::model::{DeckCompat, Price, StoreApp, UnixSeconds};
use crate::text::{count, money, percent};

/// Which rule a violation comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConstraintKind {
    Platform,
    MinReviewScore,
    Budget,
    MinDiscount,
}

/// A rule a candidate does not satisfy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub kind: ConstraintKind,
    pub memory_id: MemoryId,
    /// One factual sentence.
    pub reason: String,
    /// For price rules: the price at which the rule would be satisfied.
    pub target_price_cents: Option<u64>,
}

/// A rule that could not be checked because the fact it needs is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unverified {
    pub kind: ConstraintKind,
    pub memory_id: MemoryId,
    /// One factual sentence saying what is missing and which rule it
    /// leaves open.
    pub reason: String,
}

/// The outcome of checking one candidate against every rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evaluation {
    /// Rules the candidate demonstrably breaks: platform first, then
    /// review score, budget, discount.
    pub violations: Vec<Violation>,
    /// Rules that could not be checked for lack of data. Never a reason
    /// to exclude; always a reason to say so.
    pub unverified: Vec<Unverified>,
    /// Rules that could not be applied to the request as a whole (a
    /// budget in another currency), each as one sentence.
    pub caveats: Vec<String>,
}

impl Evaluation {
    /// True when no rule is demonstrably broken. Rules that could not be
    /// checked do not fail a candidate; see [`Evaluation::verified`].
    pub fn passes(&self) -> bool {
        self.violations.is_empty()
    }

    /// True when every rule was checked and is satisfied.
    pub fn verified(&self) -> bool {
        self.violations.is_empty() && self.unverified.is_empty()
    }

    /// The violation of one kind, if any.
    pub fn violation(&self, kind: ConstraintKind) -> Option<&Violation> {
        self.violations.iter().find(|v| v.kind == kind)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Budget {
    max_price_cents: u64,
    currency: String,
    memory_id: MemoryId,
}

/// The user's active constraint memories, ready to check candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Constraints {
    budget: Option<Budget>,
    min_discount: Option<(u8, MemoryId)>,
    min_review: Option<(u8, MemoryId)>,
    platforms: Vec<(PlatformRequirement, MemoryId)>,
}

impl Constraints {
    /// Compiles the active constraint memories. Storage keeps at most one
    /// memory per rule kind; should a list still hold several, the most
    /// recently updated wins, like it would in storage.
    pub fn compile(memories: &[Memory], now: UnixSeconds) -> Self {
        let mut active: Vec<&Memory> = memories.iter().filter(|m| m.is_active(now)).collect();
        active.sort_by(|a, b| {
            a.updated_at
                .cmp(&b.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut compiled = Constraints::default();
        for memory in active {
            let id = memory.id.clone();
            match &memory.rule {
                Some(Rule::Budget {
                    max_price_cents,
                    currency,
                }) => {
                    compiled.budget = Some(Budget {
                        max_price_cents: *max_price_cents,
                        currency: currency.trim().to_uppercase(),
                        memory_id: id,
                    });
                }
                Some(Rule::MinDiscount { percent }) => {
                    compiled.min_discount = Some(((*percent).min(100), id));
                }
                Some(Rule::MinReviewScore { percent }) => {
                    compiled.min_review = Some(((*percent).min(100), id));
                }
                Some(Rule::Platform { require }) => {
                    compiled
                        .platforms
                        .retain(|(existing, _)| existing != require);
                    compiled.platforms.push((*require, id));
                }
                _ => {}
            }
        }
        compiled
    }

    pub fn is_empty(&self) -> bool {
        self == &Constraints::default()
    }

    /// The budget, when it is in the given currency.
    pub fn budget_cents(&self, currency: &str) -> Option<u64> {
        self.budget
            .as_ref()
            .filter(|b| b.currency.eq_ignore_ascii_case(currency))
            .map(|b| b.max_price_cents)
    }

    /// Checks a candidate against every rule.
    pub fn evaluate(&self, app: &StoreApp, owned: bool) -> Evaluation {
        let mut evaluation = Evaluation::default();
        for (require, memory_id) in &self.platforms {
            let (kind, memory_id) = (ConstraintKind::Platform, memory_id.clone());
            match platform_finding(app, *require) {
                Finding::Met => {}
                Finding::Broken(reason) => evaluation.violations.push(Violation {
                    kind,
                    memory_id,
                    reason,
                    target_price_cents: None,
                }),
                Finding::Unknown(reason) => evaluation.unverified.push(Unverified {
                    kind,
                    memory_id,
                    reason,
                }),
            }
        }
        self.check_reviews(app, &mut evaluation);
        match payable(app, owned) {
            Payable::Price(price) => {
                self.check_budget(price, &mut evaluation);
                evaluation.violations.extend(self.discount_violation(price));
            }
            Payable::Nothing => {}
            Payable::Unlisted => self.price_unknown(&mut evaluation),
        }
        evaluation
    }

    /// The first rule the candidate demonstrably breaks, if any.
    /// Convenient for filtering; rules that could not be checked are not
    /// reported here.
    pub fn check(&self, app: &StoreApp, owned: bool) -> Option<Violation> {
        self.evaluate(app, owned).violations.into_iter().next()
    }

    fn check_reviews(&self, app: &StoreApp, evaluation: &mut Evaluation) {
        let Some((minimum, memory_id)) = self.min_review.as_ref() else {
            return;
        };
        let kind = ConstraintKind::MinReviewScore;
        let rated = app
            .reviews
            .as_ref()
            .and_then(|reviews| Some((reviews.positive_ratio()?, reviews)));
        let Some((ratio, reviews)) = rated else {
            evaluation.unverified.push(Unverified {
                kind,
                memory_id: memory_id.clone(),
                reason: format!(
                    "Has no user reviews, so your minimum of {minimum}% positive could not be checked."
                ),
            });
            return;
        };
        // Compared as shown: the store rounds to whole percent, and the
        // counts may themselves be reconstructed from that rounded figure.
        let shown = percent(ratio);
        if shown < *minimum {
            evaluation.violations.push(Violation {
                kind,
                memory_id: memory_id.clone(),
                reason: format!(
                    "{shown}% of {} user reviews are positive, below your minimum of {minimum}%.",
                    count(reviews.total())
                ),
                target_price_cents: None,
            });
        }
    }

    /// Spending rules for something that should have a price and has none.
    fn price_unknown(&self, evaluation: &mut Evaluation) {
        if let Some(budget) = &self.budget {
            evaluation.unverified.push(Unverified {
                kind: ConstraintKind::Budget,
                memory_id: budget.memory_id.clone(),
                reason: "No price is listed, so your budget could not be checked.".to_owned(),
            });
        }
        if let Some((minimum, memory_id)) = &self.min_discount {
            evaluation.unverified.push(Unverified {
                kind: ConstraintKind::MinDiscount,
                memory_id: memory_id.clone(),
                reason: format!(
                    "No price is listed, so your minimum discount of {minimum}% could not be checked."
                ),
            });
        }
    }

    fn check_budget(&self, price: &Price, evaluation: &mut Evaluation) {
        let Some(budget) = &self.budget else {
            return;
        };
        if !budget.currency.eq_ignore_ascii_case(&price.currency) {
            evaluation.caveats.push(format!(
                "Your budget is in {} but this store region prices in {}; the budget was not applied because no exchange rate is assumed.",
                budget.currency, price.currency
            ));
            evaluation.unverified.push(Unverified {
                kind: ConstraintKind::Budget,
                memory_id: budget.memory_id.clone(),
                reason: format!(
                    "Priced in {}, so your budget in {} could not be checked.",
                    price.currency, budget.currency
                ),
            });
            return;
        }
        if price.final_cents > budget.max_price_cents {
            evaluation.violations.push(Violation {
                kind: ConstraintKind::Budget,
                memory_id: budget.memory_id.clone(),
                reason: format!(
                    "Costs {}, above your budget of {}.",
                    money(price.final_cents, &price.currency),
                    money(budget.max_price_cents, &price.currency)
                ),
                target_price_cents: Some(budget.max_price_cents),
            });
        }
    }

    fn discount_violation(&self, price: &Price) -> Option<Violation> {
        let (minimum, memory_id) = self.min_discount.as_ref()?;
        if price.discount_percent >= *minimum {
            return None;
        }
        let reason = if price.is_discounted() {
            format!(
                "Discounted by {}%, below your minimum of {minimum}%.",
                price.discount_percent
            )
        } else {
            format!("Not discounted; you only buy at {minimum}% off or more.")
        };
        Some(Violation {
            kind: ConstraintKind::MinDiscount,
            memory_id: memory_id.clone(),
            reason,
            target_price_cents: Some(discounted(price.initial_cents, *minimum)),
        })
    }
}

/// What a candidate costs the user now.
enum Payable<'a> {
    Price(&'a Price),
    /// Owned, free, or listed at zero: spending rules do not apply.
    Nothing,
    /// Should cost something, but no price is listed.
    Unlisted,
}

fn payable(app: &StoreApp, owned: bool) -> Payable<'_> {
    if owned || app.is_free {
        return Payable::Nothing;
    }
    match &app.price {
        Some(price) if price.final_cents > 0 => Payable::Price(price),
        Some(_) => Payable::Nothing,
        None => Payable::Unlisted,
    }
}

/// What the store data says about one requirement.
enum Finding {
    Met,
    /// The data contradicts the requirement; one sentence saying how.
    Broken(String),
    /// The data needed is missing; one sentence saying what.
    Unknown(String),
}

/// `initial` after a discount of `percent`, rounded down like Steam does.
fn discounted(initial_cents: u64, percent: u8) -> u64 {
    let keep = u128::from(100 - percent.min(100));
    (u128::from(initial_cents) * keep / 100) as u64
}

fn platform_finding(app: &StoreApp, require: PlatformRequirement) -> Finding {
    match require {
        PlatformRequirement::Windows => os_finding(app, app.platforms.windows, "Windows"),
        PlatformRequirement::Mac => os_finding(app, app.platforms.mac, "macOS"),
        // Valve rates Deck compatibility by running the game on SteamOS,
        // which is Linux. A Playable or Verified rating therefore shows
        // the game runs on Linux through Proton even without a native port.
        PlatformRequirement::Linux => {
            let via_proton = matches!(app.deck, Some(DeckCompat::Playable | DeckCompat::Verified));
            os_finding(app, app.platforms.linux || via_proton, "Linux")
        }
        PlatformRequirement::DeckVerified => deck_finding(app.deck, DeckCompat::Verified),
        PlatformRequirement::DeckPlayable => deck_finding(app.deck, DeckCompat::Playable),
    }
}

/// An operating-system requirement against the listed platforms. A store
/// page that lists no platform at all is missing data, not a game that
/// runs nowhere.
fn os_finding(app: &StoreApp, supported: bool, name: &str) -> Finding {
    if supported {
        return Finding::Met;
    }
    let platforms = app.platforms;
    if platforms.windows || platforms.mac || platforms.linux {
        Finding::Broken(format!("Does not list {name} support, which you require."))
    } else {
        Finding::Unknown(format!(
            "No platform support is listed, so your {name} requirement could not be checked."
        ))
    }
}

/// A Steam Deck requirement against Valve's rating. No rating, or the
/// rating "Unknown", is missing data: most of the catalogue is unrated.
fn deck_finding(rating: Option<DeckCompat>, required: DeckCompat) -> Finding {
    let wanted = if required == DeckCompat::Verified {
        "Verified"
    } else {
        "Playable or better"
    };
    match rating {
        Some(DeckCompat::Unknown) | None => Finding::Unknown(format!(
            "Steam Deck compatibility is not rated, so your requirement of {wanted} could not be checked."
        )),
        Some(rating) if rating >= required => Finding::Met,
        Some(DeckCompat::Unsupported) => Finding::Broken(format!(
            "Rated Unsupported on Steam Deck; you require {wanted}."
        )),
        Some(_) => Finding::Broken(format!(
            "Rated Playable on Steam Deck; you require {wanted}."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemorySource;
    use crate::model::{Platforms, ReviewSummary};
    use crate::testing::{price, store_app};

    const NOW: UnixSeconds = 1_800_000_000;

    fn memory(id: &str, rule: Rule) -> Memory {
        Memory {
            id: MemoryId(id.to_owned()),
            text: "user statement".to_owned(),
            rule: Some(rule),
            source: MemorySource::Conversation,
            created_at: NOW - 10,
            updated_at: NOW - 10,
            expires_at: None,
        }
    }

    fn budget(cents: u64, currency: &str) -> Memory {
        memory(
            "budget",
            Rule::Budget {
                max_price_cents: cents,
                currency: currency.to_owned(),
            },
        )
    }

    fn platform(require: PlatformRequirement) -> Memory {
        memory("platform", Rule::Platform { require })
    }

    fn compile(memories: &[Memory]) -> Constraints {
        Constraints::compile(memories, NOW)
    }

    fn game() -> StoreApp {
        store_app(1, "Game", &["Action"])
    }

    #[test]
    fn no_memories_no_constraints() {
        let constraints = compile(&[]);
        assert!(constraints.is_empty());
        assert!(constraints.evaluate(&game(), false).passes());
    }

    #[test]
    fn budget_applies_to_the_price_paid_now() {
        let constraints = compile(&[budget(1500, "usd")]);
        let violation = constraints.check(&game(), false).expect("over budget");
        assert_eq!(violation.kind, ConstraintKind::Budget);
        assert_eq!(violation.memory_id, MemoryId("budget".into()));
        assert_eq!(
            violation.reason,
            "Costs 19.99 USD, above your budget of 15.00 USD."
        );
        assert_eq!(violation.target_price_cents, Some(1500));

        let mut on_sale = game();
        on_sale.price = Some(price("USD", 1999, 50));
        assert!(constraints.check(&on_sale, false).is_none());
        assert_eq!(constraints.budget_cents("USD"), Some(1500));
    }

    #[test]
    fn spending_rules_ignore_owned_and_free_games() {
        let constraints = compile(&[
            budget(100, "USD"),
            memory("discount", Rule::MinDiscount { percent: 50 }),
        ]);
        assert_eq!(constraints.evaluate(&game(), false).violations.len(), 2);
        assert!(constraints.evaluate(&game(), true).passes());
        let mut free = game();
        free.is_free = true;
        free.price = None;
        assert!(constraints.evaluate(&free, false).passes());
        let mut zero = game();
        zero.price = Some(price("USD", 0, 0));
        assert!(constraints.evaluate(&zero, false).passes());
        assert!(constraints.evaluate(&zero, false).verified());
        assert!(constraints.evaluate(&game(), true).verified());
    }

    #[test]
    fn a_missing_price_leaves_spending_rules_unchecked() {
        let constraints = compile(&[
            budget(1500, "USD"),
            memory("discount", Rule::MinDiscount { percent: 50 }),
        ]);
        let mut unpriced = game();
        unpriced.price = None;
        let evaluation = constraints.evaluate(&unpriced, false);
        assert!(evaluation.passes() && !evaluation.verified());
        let open: Vec<(ConstraintKind, &str)> = evaluation
            .unverified
            .iter()
            .map(|u| (u.kind, u.memory_id.0.as_str()))
            .collect();
        assert_eq!(
            open,
            [
                (ConstraintKind::Budget, "budget"),
                (ConstraintKind::MinDiscount, "discount"),
            ]
        );
        assert!(
            evaluation.unverified[0]
                .reason
                .contains("could not be checked")
        );
        // Owned: nothing to spend, nothing left open.
        assert!(constraints.evaluate(&unpriced, true).verified());
    }

    #[test]
    fn a_budget_in_another_currency_is_skipped_with_a_caveat() {
        let constraints = compile(&[budget(100, "EUR")]);
        let evaluation = constraints.evaluate(&game(), false);
        assert!(evaluation.passes(), "no exchange rate is guessed");
        assert_eq!(evaluation.caveats.len(), 1);
        assert!(evaluation.caveats[0].contains("EUR") && evaluation.caveats[0].contains("USD"));
        assert_eq!(constraints.budget_cents("USD"), None);
        assert_eq!(evaluation.unverified.len(), 1);
        assert_eq!(evaluation.unverified[0].kind, ConstraintKind::Budget);
        assert_eq!(evaluation.unverified[0].memory_id.0, "budget");
    }

    #[test]
    fn minimum_discount_names_the_target_price() {
        let constraints = compile(&[memory("discount", Rule::MinDiscount { percent: 50 })]);
        let full = constraints.check(&game(), false).expect("not discounted");
        assert_eq!(full.kind, ConstraintKind::MinDiscount);
        assert_eq!(
            full.reason,
            "Not discounted; you only buy at 50% off or more."
        );
        assert_eq!(full.target_price_cents, Some(999));

        let mut some = game();
        some.price = Some(price("USD", 1999, 30));
        let partial = constraints.check(&some, false).expect("too small");
        assert_eq!(
            partial.reason,
            "Discounted by 30%, below your minimum of 50%."
        );

        let mut enough = game();
        enough.price = Some(price("USD", 1999, 50));
        assert!(constraints.check(&enough, false).is_none());
    }

    #[test]
    fn the_review_rule_compares_the_percentage_the_user_sees() {
        let constraints = compile(&[memory("reviews", Rule::MinReviewScore { percent: 80 })]);
        let with = |positive: u32, negative: u32| {
            let mut app = game();
            app.reviews = Some(ReviewSummary {
                positive,
                negative,
                label: None,
            });
            constraints.check(&app, false)
        };
        // 999 reviews at "80%": the counts, rebuilt from the rounded
        // percentage, give 79.98%. The store shows 80%, and so do we.
        assert!(with(799, 200).is_none());
        assert!(with(795, 205).is_none(), "79.5% is shown as 80%");
        let below = with(794, 206).expect("79.4% is shown as 79%");
        assert_eq!(
            below.reason,
            "79% of 1,000 user reviews are positive, below your minimum of 80%."
        );
        assert!(with(800, 200).is_none());
    }

    #[test]
    fn a_game_without_reviews_leaves_the_review_rule_unchecked() {
        let constraints = compile(&[memory("reviews", Rule::MinReviewScore { percent: 85 })]);
        let mut app = game();
        app.reviews = Some(ReviewSummary {
            positive: 740,
            negative: 260,
            label: None,
        });
        let violation = constraints
            .check(&app, true)
            .expect("applies to owned games");
        assert_eq!(
            violation.reason,
            "74% of 1,000 user reviews are positive, below your minimum of 85%."
        );
        for reviews in [
            None,
            Some(ReviewSummary {
                positive: 0,
                negative: 0,
                label: None,
            }),
        ] {
            app.reviews = reviews;
            let evaluation = constraints.evaluate(&app, false);
            assert!(evaluation.passes() && !evaluation.verified());
            assert_eq!(
                evaluation.unverified[0].kind,
                ConstraintKind::MinReviewScore
            );
            assert_eq!(evaluation.unverified[0].memory_id.0, "reviews");
            assert_eq!(
                evaluation.unverified[0].reason,
                "Has no user reviews, so your minimum of 85% positive could not be checked."
            );
        }
    }

    #[test]
    fn operating_system_rules_use_the_platform_flags() {
        let mac = compile(&[platform(PlatformRequirement::Mac)]);
        let violation = mac.check(&game(), true).expect("windows only");
        assert_eq!(violation.kind, ConstraintKind::Platform);
        assert_eq!(
            violation.reason,
            "Does not list macOS support, which you require."
        );

        // A page that lists no platform at all is missing data: the rule
        // is left unchecked, it does not fail.
        let mut unknown = game();
        unknown.platforms = Platforms::default();
        let evaluation = mac.evaluate(&unknown, true);
        assert!(evaluation.passes() && !evaluation.verified());
        assert_eq!(evaluation.unverified[0].memory_id.0, "platform");
        assert_eq!(
            evaluation.unverified[0].reason,
            "No platform support is listed, so your macOS requirement could not be checked."
        );

        assert!(
            compile(&[platform(PlatformRequirement::Windows)])
                .check(&game(), false)
                .is_none()
        );
    }

    #[test]
    fn linux_accepts_native_ports_and_proton() {
        let linux = compile(&[platform(PlatformRequirement::Linux)]);
        assert!(linux.check(&game(), false).is_some());
        let mut native = game();
        native.platforms.linux = true;
        assert!(linux.check(&native, false).is_none());
        let mut proton = game();
        proton.deck = Some(DeckCompat::Playable);
        assert!(linux.check(&proton, false).is_none());
    }

    #[test]
    fn deck_rules_distinguish_unknown_from_unsupported() {
        let verified = compile(&[platform(PlatformRequirement::DeckVerified)]);
        let playable = compile(&[platform(PlatformRequirement::DeckPlayable)]);
        let rated = |rating: Option<DeckCompat>| {
            let mut app = game();
            app.deck = rating;
            app
        };

        assert!(
            verified
                .check(&rated(Some(DeckCompat::Verified)), true)
                .is_none()
        );
        assert!(
            playable
                .check(&rated(Some(DeckCompat::Verified)), true)
                .is_none()
        );
        assert!(
            playable
                .check(&rated(Some(DeckCompat::Playable)), true)
                .is_none()
        );

        let only_playable = verified
            .check(&rated(Some(DeckCompat::Playable)), true)
            .expect("fails");
        assert!(only_playable.reason.starts_with("Rated Playable"));

        let unsupported = playable
            .check(&rated(Some(DeckCompat::Unsupported)), true)
            .expect("fails");
        assert!(unsupported.reason.starts_with("Rated Unsupported"));

        // Unrated by Valve, or a store page without the rating: the rule
        // could not be checked. That is not a violation.
        for rating in [None, Some(DeckCompat::Unknown)] {
            for rule in [&verified, &playable] {
                let evaluation = rule.evaluate(&rated(rating), false);
                assert!(evaluation.passes() && !evaluation.verified());
                let open = &evaluation.unverified[0];
                assert_eq!(open.kind, ConstraintKind::Platform);
                assert_eq!(open.memory_id.0, "platform");
                assert!(open.reason.contains("not rated"));
                assert!(open.reason.contains("could not be checked"));
                assert!(!open.reason.contains("Unsupported"));
            }
        }
    }

    #[test]
    fn of_several_live_memories_of_one_kind_the_newest_applies() {
        let lasting = budget(5000, "USD");
        let mut temporary = budget(1000, "USD");
        temporary.id = MemoryId("tight".to_owned());
        temporary.updated_at = NOW - 5;
        temporary.expires_at = Some(NOW + 100);
        let memories = [temporary, lasting];
        let live = Constraints::compile(&memories, NOW);
        assert_eq!(live.budget_cents("USD"), Some(1000));
        assert_eq!(
            live.check(&game(), false).map(|v| v.memory_id.0),
            Some("tight".to_owned())
        );
        // After the temporary one has expired the lasting one is back.
        let later = Constraints::compile(&memories, NOW + 100);
        assert_eq!(later.budget_cents("USD"), Some(5000));
        assert!(later.check(&game(), false).is_none());
    }

    #[test]
    fn violations_come_in_priority_order() {
        let constraints = compile(&[
            memory("discount", Rule::MinDiscount { percent: 50 }),
            budget(100, "USD"),
            platform(PlatformRequirement::Mac),
        ]);
        let evaluation = constraints.evaluate(&game(), false);
        let kinds: Vec<ConstraintKind> = evaluation.violations.iter().map(|v| v.kind).collect();
        assert_eq!(
            kinds,
            [
                ConstraintKind::Platform,
                ConstraintKind::Budget,
                ConstraintKind::MinDiscount
            ]
        );
        assert!(evaluation.violation(ConstraintKind::Budget).is_some());
        assert!(
            evaluation
                .violation(ConstraintKind::MinReviewScore)
                .is_none()
        );
    }

    #[test]
    fn expired_and_superseded_memories_do_not_apply() {
        let mut expired = budget(100, "USD");
        expired.expires_at = Some(NOW - 1);
        assert!(compile(&[expired]).is_empty());

        let mut newer = budget(5000, "USD");
        newer.id = MemoryId("newer".into());
        newer.updated_at = NOW - 1;
        let constraints = compile(&[newer, budget(100, "USD")]);
        assert_eq!(constraints.budget_cents("USD"), Some(5000));
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        let constraints = compile(&[
            memory("discount", Rule::MinDiscount { percent: 255 }),
            budget(u64::MAX, "USD"),
        ]);
        let mut app = game();
        app.price = Some(Price {
            currency: "USD".into(),
            initial_cents: u64::MAX,
            final_cents: u64::MAX,
            discount_percent: 0,
            discount_ends_at: None,
        });
        let evaluation = constraints.evaluate(&app, false);
        assert_eq!(
            evaluation
                .violation(ConstraintKind::MinDiscount)
                .and_then(|v| v.target_price_cents),
            Some(0)
        );
    }
}
