//! Keeps the MCP Apps sample payloads in `crates/server/ui/samples` in step
//! with the real output types.
//!
//! The views render exactly what the tools return as `structuredContent`.
//! Each sample must deserialize into the type its tool returns and
//! serialize back to the same JSON, so a renamed field, a changed enum
//! value or a stale optional key fails here instead of in a browser.

use std::fs;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use steam_mcp_core::memory::{Memory, MemoryKind, Rule};
use steam_mcp_core::output::{BuyAdvice, RecommendationSet, Verdict};

/// `structuredContent` of `get_buy_advice`.
#[derive(Debug, Serialize, Deserialize)]
struct BuyAdviceResult {
    advice: Vec<BuyAdvice>,
}

/// `structuredContent` of `list_memories`.
#[derive(Debug, Serialize, Deserialize)]
struct MemoryList {
    memories: Vec<Memory>,
}

fn samples_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../server/ui/samples")
}

/// Loads every sample whose file name starts with `prefix`, checking that
/// it round-trips through `T` without losing or inventing anything.
fn load<T: DeserializeOwned + Serialize>(prefix: &str) -> Vec<(String, T)> {
    let mut names: Vec<String> = fs::read_dir(samples_dir())
        .expect("samples directory exists")
        .map(|entry| {
            entry
                .expect("readable directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(prefix) && name.ends_with(".json"))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no samples named {prefix}*.json");

    names
        .into_iter()
        .map(|name| {
            let raw = fs::read_to_string(samples_dir().join(&name))
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            let original: Value =
                serde_json::from_str(&raw).unwrap_or_else(|err| panic!("{name}: {err}"));
            let typed: T = serde_json::from_value(original.clone())
                .unwrap_or_else(|err| panic!("{name} does not match the output type: {err}"));
            let again = serde_json::to_value(&typed).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(
                again, original,
                "{name} is not what the server would serialize (unknown, missing or misspelled keys)"
            );
            (name, typed)
        })
        .collect()
}

#[test]
fn recommendation_samples_match_the_output_type() {
    let samples = load::<RecommendationSet>("recommendations");
    let all: Vec<_> = samples.iter().flat_map(|(_, set)| &set.items).collect();

    // The edge cases the view is tested against must stay in the samples.
    assert!(all.iter().any(|r| r.game.is_free), "a free game");
    assert!(
        all.iter()
            .any(|r| !r.game.is_free && r.game.price.is_none()),
        "a game without a price"
    );
    assert!(
        all.iter().any(|r| r.game.header_image.is_none()),
        "a game without artwork"
    );
    assert!(
        all.iter().any(|r| r.game.review_percent.is_none()),
        "a game without reviews"
    );
    assert!(all.iter().any(|r| r.game.owned.is_some()), "an owned game");
    assert!(all.iter().any(|r| r.game.on_wishlist), "a wishlist game");
    assert!(
        all.iter()
            .any(|r| r.game.price.as_ref().is_some_and(|p| p.is_discounted())),
        "a discounted game"
    );
    assert!(
        samples.iter().any(|(_, set)| set.items.is_empty()),
        "an empty result"
    );
    assert!(
        samples
            .iter()
            .any(|(_, set)| set.coverage.sampled.is_some()),
        "an analysis of the most played games only"
    );
    assert!(
        samples
            .iter()
            .any(|(_, set)| !set.excluded.is_empty() && !set.notes.is_empty()),
        "exclusions and notes"
    );
}

#[test]
fn buy_advice_samples_match_the_output_type() {
    let samples = load::<BuyAdviceResult>("buy-advice");
    let all: Vec<_> = samples
        .iter()
        .flat_map(|(_, result)| &result.advice)
        .collect();

    for verdict in [
        Verdict::BuyNow,
        Verdict::WaitForSale,
        Verdict::Consider,
        Verdict::Skip,
        Verdict::AlreadyOwned,
        Verdict::NotReleased,
        Verdict::Free,
    ] {
        assert!(
            all.iter().any(|a| a.verdict == verdict),
            "a sample with verdict {verdict:?}"
        );
    }
    assert!(
        all.iter().any(|a| a.price_history.is_none()),
        "no price history"
    );
    assert!(all.iter().any(|a| a.taste.is_none()), "no taste match");
    assert!(all.iter().any(|a| a.factors.is_empty()), "no factors");
    assert!(all.iter().any(|a| !a.missing.is_empty()), "missing data");
    assert!(all.iter().any(|a| !a.notes.is_empty()), "notes");
    assert!(
        samples
            .iter()
            .all(|(_, result)| (1..=5).contains(&result.advice.len())),
        "the tool returns advice for one to five games"
    );
}

#[test]
fn memory_samples_match_the_output_type() {
    let samples = load::<MemoryList>("memories");
    let all: Vec<_> = samples
        .iter()
        .flat_map(|(_, list)| &list.memories)
        .collect();

    for kind in [
        MemoryKind::Note,
        MemoryKind::Taste,
        MemoryKind::Constraint,
        MemoryKind::GameFeedback,
    ] {
        assert!(all.iter().any(|m| m.kind() == kind), "a {kind:?} memory");
    }
    // One sample per rule variant, so every summary in the view has a case.
    let has = |pred: fn(&Rule) -> bool| all.iter().any(|m| m.rule.as_ref().is_some_and(pred));
    assert!(has(|r| matches!(r, Rule::Taste { .. })));
    assert!(has(|r| matches!(r, Rule::Budget { .. })));
    assert!(has(|r| matches!(r, Rule::MinDiscount { .. })));
    assert!(has(|r| matches!(r, Rule::Platform { .. })));
    assert!(has(|r| matches!(r, Rule::MinReviewScore { .. })));
    assert!(has(|r| matches!(r, Rule::GameFeedback { .. })));

    assert!(
        all.iter().any(|m| m.expires_at.is_some()),
        "an expiring memory"
    );
    assert!(
        samples.iter().any(|(_, list)| list.memories.is_empty()),
        "an empty list"
    );
}
