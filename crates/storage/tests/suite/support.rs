//! Shared fixtures and builders.

use std::sync::Arc;

use steam_mcp_core::memory::{
    GameVerdict, MemoryFilter, MemorySource, NewMemory, PlatformRequirement, Rule, Sentiment,
};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::testing::FixedClock;
use steam_mcp_core::{AppId, Error};
use steam_mcp_storage::Database;

pub use steam_mcp_core::testing::{other_user as bob, test_user as alice};

/// The instant every test clock starts at.
pub const T0: UnixSeconds = 1_800_000_000;

pub fn clock() -> Arc<FixedClock> {
    Arc::new(FixedClock::new(T0))
}

pub async fn in_memory_db(clock: &Arc<FixedClock>) -> Database {
    Database::open_in_memory(clock.clone())
        .await
        .expect("open in-memory database")
}

pub fn note(text: &str) -> NewMemory {
    NewMemory {
        text: text.to_owned(),
        rule: None,
        source: MemorySource::Conversation,
        expires_at: None,
    }
}

pub fn with_rule(text: &str, rule: Rule) -> NewMemory {
    NewMemory {
        rule: Some(rule),
        ..note(text)
    }
}

pub fn taste_rule(subject: &str, sentiment: Sentiment) -> Rule {
    Rule::Taste {
        subject: subject.to_owned(),
        sentiment,
    }
}

pub fn taste(subject: &str, sentiment: Sentiment) -> NewMemory {
    with_rule(
        &format!("feels {sentiment:?} about {subject}"),
        taste_rule(subject, sentiment),
    )
}

pub fn budget_rule(max_price_cents: u64) -> Rule {
    Rule::Budget {
        max_price_cents,
        currency: "EUR".to_owned(),
    }
}

/// One rule of every variant, to prove each survives a round trip.
pub fn every_rule() -> Vec<Rule> {
    vec![
        taste_rule("Rogue-like", Sentiment::Love),
        budget_rule(2_000),
        Rule::MinDiscount { percent: 50 },
        Rule::Platform {
            require: PlatformRequirement::DeckVerified,
        },
        Rule::MinReviewScore { percent: 80 },
        Rule::GameFeedback {
            app_id: AppId(620),
            name: "Portal 2".to_owned(),
            verdict: GameVerdict::Loved,
        },
    ]
}

pub fn everything() -> MemoryFilter {
    MemoryFilter {
        include_expired: true,
        ..MemoryFilter::default()
    }
}

pub fn matching(query: &str) -> MemoryFilter {
    MemoryFilter {
        query: Some(query.to_owned()),
        ..MemoryFilter::default()
    }
}

#[track_caller]
pub fn assert_invalid_input<T: std::fmt::Debug>(result: Result<T, Error>) {
    match result {
        Err(Error::InvalidInput(_)) => {}
        other => panic!("expected InvalidInput, got {other:?}"),
    }
}

/// Generates a `sqlite` and a `reference` test module that each run every
/// listed scenario against one implementation of the same trait.
///
/// `$fixture` must offer `async fn sqlite()` and `fn reference()` returning
/// a value with a `store` (boxed trait object) and a `clock`.
macro_rules! run_against_both {
    ($fixture:ident: $($scenario:ident),+ $(,)?) => {
        mod sqlite {
            $(
                #[tokio::test]
                async fn $scenario() {
                    let fixture = super::$fixture::sqlite().await;
                    super::$scenario(fixture.store.as_ref(), &fixture.clock).await;
                }
            )+
        }

        mod reference {
            $(
                #[tokio::test]
                async fn $scenario() {
                    let fixture = super::$fixture::reference();
                    super::$scenario(fixture.store.as_ref(), &fixture.clock).await;
                }
            )+
        }
    };
}

pub(crate) use run_against_both;
