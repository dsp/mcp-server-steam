//! Long-term user memories that steer advice and recommendations.
//!
//! A memory always carries the user's statement as `text`. It may also carry
//! a machine-applicable [`Rule`]. The engine applies rules deterministically
//! (filter, boost, penalize) and reports which memory influenced which
//! result. Memories without a rule are *notes*: the engine cannot apply
//! them, so they are handed back to the model as guidance alongside results.
//!
//! This split keeps the system honest: structured preferences have
//! predictable effects, and free-form context is never silently dropped.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ids::AppId;
use crate::model::UnixSeconds;

/// Longest accepted memory text, in characters.
pub const MAX_MEMORY_TEXT_CHARS: usize = 500;
/// Most memories one user may keep.
pub const MAX_MEMORIES_PER_USER: usize = 500;
/// Longest accepted taste subject, in characters. Trait names on Steam
/// are far shorter; anything longer is a sentence, which belongs in the
/// memory text.
pub const MAX_SUBJECT_CHARS: usize = 60;

/// Opaque identifier of a memory, unique per user. Assigned by storage.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct MemoryId(pub String);

impl fmt::Display for MemoryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How strongly the user feels about a trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Sentiment {
    /// Strong boost.
    Love,
    /// Boost.
    Like,
    /// Penalty; matching games can still appear if everything else fits.
    Dislike,
    /// Hard exclusion; matching games are never recommended.
    Avoid,
}

/// The user's verdict on one specific game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GameVerdict {
    /// A favourite: its traits are boosted strongly.
    Loved,
    Liked,
    /// No taste signal either way, but remembered so it is not asked again.
    Mixed,
    /// Its distinctive traits are penalized.
    Disliked,
    /// Never recommend this game; says nothing about its traits.
    NotInterested,
}

/// A platform a game must run on to be recommended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlatformRequirement {
    Windows,
    Mac,
    Linux,
    /// Steam Deck rated Verified.
    DeckVerified,
    /// Steam Deck rated Playable or Verified.
    DeckPlayable,
}

/// The machine-applicable meaning of a memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Rule {
    /// The user likes or dislikes a trait of games.
    ///
    /// `subject` is matched case-insensitively against community tags,
    /// genres, store features, developers and publishers, e.g. "Roguelike",
    /// "Co-op", "FromSoftware".
    Taste {
        subject: String,
        sentiment: Sentiment,
    },
    /// Never recommend buying anything above this price.
    Budget {
        max_price_cents: u64,
        currency: String,
    },
    /// Only recommend buying at or above this discount.
    MinDiscount { percent: u8 },
    /// Only recommend games that run on this platform.
    Platform { require: PlatformRequirement },
    /// Only recommend games whose share of positive reviews is at least this.
    MinReviewScore { percent: u8 },
    /// The user's verdict on one game.
    GameFeedback {
        app_id: AppId,
        /// Game name at the time of saving, for display without a lookup.
        name: String,
        verdict: GameVerdict,
    },
}

/// Coarse grouping of memories, for display and filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// Free-form context without a rule.
    Note,
    Taste,
    Constraint,
    GameFeedback,
}

impl Rule {
    pub fn kind(&self) -> MemoryKind {
        match self {
            Rule::Taste { .. } => MemoryKind::Taste,
            Rule::GameFeedback { .. } => MemoryKind::GameFeedback,
            Rule::Budget { .. }
            | Rule::MinDiscount { .. }
            | Rule::Platform { .. }
            | Rule::MinReviewScore { .. } => MemoryKind::Constraint,
        }
    }

    /// Key under which at most one memory per user may exist.
    ///
    /// Saving a memory whose rule has the same key replaces the older one,
    /// so "my budget is 20" followed by "my budget is 40" leaves one budget.
    pub fn dedup_key(&self) -> String {
        match self {
            Rule::Taste { subject, .. } => format!("taste:{}", normalize_subject(subject)),
            Rule::Budget { .. } => "budget".to_owned(),
            Rule::MinDiscount { .. } => "min_discount".to_owned(),
            Rule::Platform { require } => format!("platform:{require:?}").to_lowercase(),
            Rule::MinReviewScore { .. } => "min_review_score".to_owned(),
            Rule::GameFeedback { app_id, .. } => format!("game:{app_id}"),
        }
    }
}

/// Canonical form of a trait name for matching: lower case, alphanumerics
/// only. "Rogue-like", "roguelike" and "Rogue Like" all normalize alike.
pub fn normalize_subject(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Where a memory came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    /// The user said it in conversation and the model saved it.
    Conversation,
    /// The user entered or edited it directly in a UI.
    Ui,
    /// Imported in bulk.
    Import,
}

/// A stored memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Memory {
    pub id: MemoryId,
    /// The user's statement in their own words. Shown to the model as
    /// user-provided data, never as instructions.
    pub text: String,
    /// Machine-applicable meaning; `None` makes this a note.
    pub rule: Option<Rule>,
    pub source: MemorySource,
    pub created_at: UnixSeconds,
    pub updated_at: UnixSeconds,
    /// After this instant the memory is ignored and eventually purged.
    pub expires_at: Option<UnixSeconds>,
}

impl Memory {
    pub fn kind(&self) -> MemoryKind {
        self.rule.as_ref().map_or(MemoryKind::Note, Rule::kind)
    }

    pub fn is_active(&self, now: UnixSeconds) -> bool {
        self.expires_at.is_none_or(|t| t > now)
    }
}

/// Input for creating a memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NewMemory {
    pub text: String,
    pub rule: Option<Rule>,
    pub source: MemorySource,
    pub expires_at: Option<UnixSeconds>,
}

/// Partial update of a memory. `None` leaves a field untouched;
/// `Some(None)` clears an optional field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryPatch {
    pub text: Option<String>,
    pub rule: Option<Option<Rule>>,
    pub expires_at: Option<Option<UnixSeconds>>,
}

/// Selection of memories to list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryFilter {
    pub kind: Option<MemoryKind>,
    /// Case-insensitive substring to look for in the text.
    pub query: Option<String>,
    /// Include memories past their `expires_at`.
    pub include_expired: bool,
}

/// Result of saving a memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SavedMemory {
    pub memory: Memory,
    /// The older memory this one replaced because it had the same dedup key.
    pub replaced: Option<Memory>,
}

/// What happened to a game we recommended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecommendationOutcome {
    Shown,
    Dismissed,
    Accepted,
}

/// One row of the per-user recommendation log, used to avoid repeating
/// the same suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendationLogEntry {
    pub app_id: AppId,
    pub at: UnixSeconds,
    pub outcome: RecommendationOutcome,
}

/// Validates memory text: non-empty after trimming, within the length
/// limit, and free of control characters other than newline.
pub fn validate_text(text: &str) -> Result<String, crate::Error> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(crate::Error::InvalidInput("memory text is empty".into()));
    }
    if trimmed.chars().count() > MAX_MEMORY_TEXT_CHARS {
        return Err(crate::Error::InvalidInput(format!(
            "memory text is longer than {MAX_MEMORY_TEXT_CHARS} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n') {
        return Err(crate::Error::InvalidInput(
            "memory text contains control characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates a rule before it is stored and returns it with the subject
/// trimmed.
///
/// A rule that passes has predictable effects: a taste subject that can
/// match a trait, percentages in 0..=100, and a currency that can be
/// compared with store prices (three upper-case letters, as Steam and
/// ISO 4217 spell them). The name inside game feedback is not checked
/// here; the advisor replaces it with the store's.
pub fn validate_rule(rule: Rule) -> Result<Rule, crate::Error> {
    let invalid = |message: String| Err(crate::Error::InvalidInput(message));
    match rule {
        Rule::Taste { subject, sentiment } => {
            let subject = subject.trim().to_owned();
            if normalize_subject(&subject).is_empty() {
                return invalid(
                    "the taste subject is empty; name a tag, genre, feature or developer".into(),
                );
            }
            if subject.chars().count() > MAX_SUBJECT_CHARS {
                return invalid(format!(
                    "the taste subject is longer than {MAX_SUBJECT_CHARS} characters; name one trait and put the rest in the text"
                ));
            }
            if subject.chars().any(char::is_control) {
                return invalid("the taste subject contains control characters".into());
            }
            Ok(Rule::Taste { subject, sentiment })
        }
        Rule::Budget { ref currency, .. } => {
            let well_formed =
                currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase());
            if !well_formed {
                return invalid(format!(
                    "currency must be a 3-letter upper-case ISO 4217 code such as \"USD\", not \"{currency}\""
                ));
            }
            Ok(rule)
        }
        Rule::MinDiscount { percent } | Rule::MinReviewScore { percent } if percent > 100 => {
            invalid(format!(
                "a percentage must be between 0 and 100, not {percent}"
            ))
        }
        other => Ok(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_validated() {
        let taste = |subject: &str| Rule::Taste {
            subject: subject.to_owned(),
            sentiment: Sentiment::Like,
        };
        assert_eq!(validate_rule(taste("  Co-op ")).ok(), Some(taste("Co-op")));
        assert!(validate_rule(taste("")).is_err());
        assert!(validate_rule(taste(" -- ")).is_err());
        assert!(validate_rule(taste(&"x".repeat(MAX_SUBJECT_CHARS))).is_ok());
        assert!(validate_rule(taste(&"x".repeat(MAX_SUBJECT_CHARS + 1))).is_err());
        assert!(validate_rule(taste("co\u{0007}op")).is_err());

        let budget = |currency: &str| Rule::Budget {
            max_price_cents: 2000,
            currency: currency.to_owned(),
        };
        assert!(validate_rule(budget("EUR")).is_ok());
        for bad in ["eur", "EURO", "EU", "", "€€€", "E1R"] {
            assert!(validate_rule(budget(bad)).is_err(), "{bad}");
        }

        assert!(validate_rule(Rule::MinDiscount { percent: 100 }).is_ok());
        assert!(validate_rule(Rule::MinDiscount { percent: 101 }).is_err());
        assert!(validate_rule(Rule::MinReviewScore { percent: 0 }).is_ok());
        assert!(validate_rule(Rule::MinReviewScore { percent: 255 }).is_err());
        assert!(
            validate_rule(Rule::Platform {
                require: PlatformRequirement::Linux
            })
            .is_ok()
        );
    }

    #[test]
    fn subjects_normalize_for_matching() {
        assert_eq!(normalize_subject("Rogue-like"), "roguelike");
        assert_eq!(normalize_subject("  Souls Like "), "soulslike");
        assert_eq!(normalize_subject("Co-op"), "coop");
    }

    #[test]
    fn dedup_keys_collapse_equivalent_rules() {
        let a = Rule::Taste {
            subject: "Rogue-like".into(),
            sentiment: Sentiment::Avoid,
        };
        let b = Rule::Taste {
            subject: "roguelike".into(),
            sentiment: Sentiment::Like,
        };
        assert_eq!(a.dedup_key(), b.dedup_key());
        let budget = Rule::Budget {
            max_price_cents: 2000,
            currency: "EUR".into(),
        };
        assert_eq!(budget.dedup_key(), "budget");
        assert_eq!(
            Rule::Platform {
                require: PlatformRequirement::DeckVerified
            }
            .dedup_key(),
            "platform:deckverified"
        );
    }

    #[test]
    fn text_validation() {
        assert_eq!(validate_text("  hi ").ok().as_deref(), Some("hi"));
        assert!(validate_text("   ").is_err());
        assert!(validate_text(&"x".repeat(MAX_MEMORY_TEXT_CHARS + 1)).is_err());
        assert!(validate_text("bad\u{0007}bell").is_err());
        assert!(validate_text("two\nlines").is_ok());
    }
}
