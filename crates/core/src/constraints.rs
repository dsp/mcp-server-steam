//! Constraint memories compiled into a checker.
//!
//! `Budget`, `MinDiscount`, `Platform` and `MinReviewScore` memories are
//! hard rules: a candidate either satisfies them or is excluded, and the
//! exclusion names the memory responsible.
//!
//! What each rule applies to:
//!
//! - **Budget** and **minimum discount** are about spending, so they only
//!   apply to things that cost money now. A game the user owns, or a free
//!   game, never violates them.
//! - **Platform** and **minimum review score** are about the game itself,
//!   so they also apply to owned games ("what should I play on my Deck").
//!
//! How unknowns are handled:
//!
//! - A budget in another currency than the store region's cannot be
//!   compared. No exchange rate is guessed: the rule is skipped and a
//!   caveat says so.
//! - A game without reviews passes a minimum review score: nothing is
//!   known against it.
//! - A game without a Steam Deck rating *fails* a Deck requirement, since
//!   the user asked for assurance, but the violation is flagged
//!   [`Violation::unknown`] and worded as "unknown", never "unsupported".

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
    /// True when the rule failed for lack of data, not because the data
    /// contradicts it.
    pub unknown: bool,
}

/// The outcome of checking one candidate against every rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evaluation {
    /// Unmet rules: platform first, then review score, budget, discount.
    pub violations: Vec<Violation>,
    /// Rules that could not be applied, each as one sentence.
    pub caveats: Vec<String>,
}

impl Evaluation {
    pub fn passes(&self) -> bool {
        self.violations.is_empty()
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
            evaluation
                .violations
                .extend(platform_violation(app, *require, memory_id));
        }
        evaluation.violations.extend(self.review_violation(app));
        if let Some(price) = payable(app, owned) {
            self.check_budget(price, &mut evaluation);
            evaluation.violations.extend(self.discount_violation(price));
        }
        evaluation
    }

    /// The first unmet rule, if any. Convenient for filtering.
    pub fn check(&self, app: &StoreApp, owned: bool) -> Option<Violation> {
        self.evaluate(app, owned).violations.into_iter().next()
    }

    fn review_violation(&self, app: &StoreApp) -> Option<Violation> {
        let (minimum, memory_id) = self.min_review.as_ref()?;
        let reviews = app.reviews.as_ref()?;
        let ratio = reviews.positive_ratio()?;
        (ratio * 100.0 < f64::from(*minimum)).then(|| Violation {
            kind: ConstraintKind::MinReviewScore,
            memory_id: memory_id.clone(),
            reason: format!(
                "{}% of {} user reviews are positive, below your minimum of {minimum}%.",
                percent(ratio),
                count(reviews.total())
            ),
            target_price_cents: None,
            unknown: false,
        })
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
                unknown: false,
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
            unknown: false,
        })
    }
}

/// The price a user would pay now, if the candidate costs money at all.
fn payable(app: &StoreApp, owned: bool) -> Option<&Price> {
    if owned || app.is_free {
        return None;
    }
    app.price.as_ref().filter(|price| price.final_cents > 0)
}

/// `initial` after a discount of `percent`, rounded down like Steam does.
fn discounted(initial_cents: u64, percent: u8) -> u64 {
    let keep = u128::from(100 - percent.min(100));
    (u128::from(initial_cents) * keep / 100) as u64
}

fn platform_violation(
    app: &StoreApp,
    require: PlatformRequirement,
    memory_id: &MemoryId,
) -> Option<Violation> {
    let (reason, unknown) = match require {
        PlatformRequirement::Windows => os_problem(app, app.platforms.windows, "Windows")?,
        PlatformRequirement::Mac => os_problem(app, app.platforms.mac, "macOS")?,
        // Valve rates Deck compatibility by running the game on SteamOS,
        // which is Linux. A Playable or Verified rating therefore shows
        // the game runs on Linux through Proton even without a native port.
        PlatformRequirement::Linux => {
            let via_proton = matches!(app.deck, Some(DeckCompat::Playable | DeckCompat::Verified));
            os_problem(app, app.platforms.linux || via_proton, "Linux")?
        }
        PlatformRequirement::DeckVerified => deck_problem(app.deck, DeckCompat::Verified)?,
        PlatformRequirement::DeckPlayable => deck_problem(app.deck, DeckCompat::Playable)?,
    };
    Some(Violation {
        kind: ConstraintKind::Platform,
        memory_id: memory_id.clone(),
        reason,
        target_price_cents: None,
        unknown,
    })
}

/// Why an operating-system requirement fails, with the unknown flag.
fn os_problem(app: &StoreApp, supported: bool, name: &str) -> Option<(String, bool)> {
    if supported {
        return None;
    }
    let platforms = app.platforms;
    let nothing_known = !(platforms.windows || platforms.mac || platforms.linux);
    Some(if nothing_known {
        (
            format!("Platform support is unknown; you require {name}."),
            true,
        )
    } else {
        (
            format!("Does not list {name} support, which you require."),
            false,
        )
    })
}

/// Why a Steam Deck requirement fails, with the unknown flag.
fn deck_problem(rating: Option<DeckCompat>, required: DeckCompat) -> Option<(String, bool)> {
    let wanted = if required == DeckCompat::Verified {
        "Verified"
    } else {
        "Playable or better"
    };
    match rating {
        Some(rating) if rating >= required => None,
        Some(DeckCompat::Playable) => Some((
            format!("Rated Playable on Steam Deck; you require {wanted}."),
            false,
        )),
        Some(DeckCompat::Unsupported) => Some((
            format!("Rated Unsupported on Steam Deck; you require {wanted}."),
            false,
        )),
        _ => Some((
            format!("Steam Deck compatibility is unknown; you require {wanted}."),
            true,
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
        let mut unpriced = game();
        unpriced.price = None;
        assert!(constraints.evaluate(&unpriced, false).passes());
    }

    #[test]
    fn a_budget_in_another_currency_is_skipped_with_a_caveat() {
        let constraints = compile(&[budget(100, "EUR")]);
        let evaluation = constraints.evaluate(&game(), false);
        assert!(evaluation.passes(), "no exchange rate is guessed");
        assert_eq!(evaluation.caveats.len(), 1);
        assert!(evaluation.caveats[0].contains("EUR") && evaluation.caveats[0].contains("USD"));
        assert_eq!(constraints.budget_cents("USD"), None);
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
    fn minimum_review_score_passes_unknown_reviews() {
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
        app.reviews = None;
        assert!(constraints.check(&app, false).is_none());
        app.reviews = Some(ReviewSummary {
            positive: 0,
            negative: 0,
            label: None,
        });
        assert!(constraints.check(&app, false).is_none());
    }

    #[test]
    fn operating_system_rules_use_the_platform_flags() {
        let mac = compile(&[platform(PlatformRequirement::Mac)]);
        let violation = mac.check(&game(), true).expect("windows only");
        assert_eq!(violation.kind, ConstraintKind::Platform);
        assert!(!violation.unknown);
        assert_eq!(
            violation.reason,
            "Does not list macOS support, which you require."
        );

        let mut unknown = game();
        unknown.platforms = Platforms::default();
        let violation = mac.check(&unknown, true).expect("unknown fails");
        assert!(violation.unknown);
        assert!(violation.reason.contains("unknown"));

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
        assert!(!only_playable.unknown);
        assert!(only_playable.reason.starts_with("Rated Playable"));

        let unsupported = playable
            .check(&rated(Some(DeckCompat::Unsupported)), true)
            .expect("fails");
        assert!(!unsupported.unknown);
        assert!(unsupported.reason.starts_with("Rated Unsupported"));

        for rating in [None, Some(DeckCompat::Unknown)] {
            let unknown = verified.check(&rated(rating), true).expect("fails");
            assert!(unknown.unknown);
            assert!(unknown.reason.contains("unknown"));
            assert!(!unknown.reason.contains("Unsupported"));
        }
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
