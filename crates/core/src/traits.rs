//! The trait vocabulary: how store metadata becomes comparable "traits",
//! and how free-text subjects are matched against them.
//!
//! A *trait* is anything that describes a game and can be shared between
//! games: a community tag, a store genre, a store feature or a developer.
//! Traits from different vocabularies with the same canonical spelling are
//! one trait ("RPG" the tag and "RPG" the genre), so nothing is counted
//! twice.
//!
//! # Matching free text against traits
//!
//! Memory subjects and request filters are written by a person or a model,
//! not picked from Steam's tag list, so matching has to forgive spelling
//! without becoming unpredictable. The rules, in full:
//!
//! 1. Names are split into words at whitespace and punctuation. Hyphens,
//!    apostrophes and dots do not split: "Co-op" and "Rogue-like" are one
//!    word each.
//! 2. Words are reduced to lower-case alphanumerics
//!    ([`crate::memory::normalize_subject`]), a plural "s" is dropped, and
//!    a short fixed alias table folds long forms onto Steam's spelling
//!    ("cooperative" → "coop").
//! 3. A subject matches a trait when the subject equals a run of whole,
//!    consecutive words of the trait. "coop" matches "Co-op" and "Online
//!    Co-Op"; "roguelike" matches "Rogue-like", "Rogue Like" and "Action
//!    Roguelike"; "horror" matches "Psychological Horror".
//!
//! What is deliberately *not* done: substring matching inside a word ("rpg"
//! does not match "JRPG"), edit distance, synonyms beyond the alias table,
//! or treating near-genres as equal ("roguelite" is not "roguelike"; Steam
//! keeps them apart and so do players). A subject never matches a trait
//! that is *broader* than itself: "online co-op" does not match "Co-op".

use crate::memory::normalize_subject;
use crate::model::StoreApp;
use crate::output::TraitKind;

/// Only the first tags of a game are used. Steam shows at most twenty; the
/// tail of longer lists (from third-party sources) is noise.
pub const MAX_TAGS: usize = 20;

/// Tag rank at which a tag counts half as much as the first tag.
///
/// Steam orders tags by how many users applied them. The top handful say
/// what the game *is* ("Souls-like", "Action RPG"); tags past the tenth are
/// usually moods and side aspects ("Great Soundtrack"). A harmonic decay
/// with a half-point at rank 4 keeps the fifth tag at 0.5 and the
/// twentieth at about 0.17, so late tags still count but cannot outvote
/// the defining ones.
const TAG_RANK_HALF: f64 = 4.0;

/// Weight of a genre relative to a top tag. Genres are unordered and
/// coarse ("Action", "RPG", "Indie"), so each counts like a mid-list tag.
const GENRE_WEIGHT: f64 = 0.5;

/// Weight of a developer relative to a top tag. A studio is a real signal
/// (people follow FromSoftware or Supergiant), but studios also change
/// style between games, so it counts like a mid-list tag.
const DEVELOPER_WEIGHT: f64 = 0.5;

/// Weight of a play-style store feature ("Online Co-op"). Features are
/// declared by the publisher and say how a game is played, not what it is
/// like, so they are the weakest vocabulary.
const FEATURE_WEIGHT: f64 = 0.3;

/// Long forms folded onto the spelling Steam uses, in canonical form.
///
/// Kept deliberately tiny: every entry is a pair that any player would
/// call the same thing. Anything debatable stays out, because a surprising
/// match on an `Avoid` memory silently removes games.
const ALIASES: &[(&str, &str)] = &[
    ("cooperative", "coop"),
    ("firstpersonshooter", "fps"),
    ("sciencefiction", "scifi"),
    ("roleplaying", "rpg"),
    ("roleplayinggame", "rpg"),
    ("massivelymultiplayer", "mmo"),
];

/// Features that describe how a game is played contain one of these word
/// stems. Everything else on Steam's feature list is platform plumbing
/// ("Steam Cloud", "Steam Trading Cards", "Family Sharing") that says
/// nothing about taste and would otherwise show up as a "liked trait" of
/// every library.
const PLAY_STYLE_FEATURE_STEMS: &[&str] = &[
    "player",
    "coop",
    "pvp",
    "mmo",
    "vr",
    "controller",
    "splitscreen",
    "sharedscreen",
    "remoteplaytogether",
];

/// Canonical spelling of a whole trait name or subject: the identity under
/// which traits are counted and compared.
pub fn canonical(raw: &str) -> String {
    fold(normalize_subject(raw))
}

/// Drops a plural "s" and applies the alias table to a normalized string.
fn fold(normalized: String) -> String {
    let singular = singular(normalized);
    ALIASES
        .iter()
        .find(|(long, _)| *long == singular)
        .map_or(singular, |(_, short)| (*short).to_owned())
}

/// Drops one trailing "s" from words long enough to be plurals.
///
/// Words of three letters or fewer ("FPS", "RTS") and words ending in
/// "ss" ("Chess") are left alone. This is not a stemmer: it exists so
/// "roguelikes" and "shooters" in a memory match the singular tags.
fn singular(word: String) -> String {
    let is_plural = word.chars().count() > 3 && word.ends_with('s') && !word.ends_with("ss");
    if is_plural {
        word[..word.len() - 1].to_owned()
    } else {
        word
    }
}

/// Splits a name into normalized words. Hyphens, apostrophes and dots
/// join; everything else that is not alphanumeric separates.
fn words(raw: &str) -> Vec<String> {
    raw.split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '\'' | '’' | '.')))
        .map(normalize_subject)
        .filter(|word| !word.is_empty())
        .collect()
}

/// A compiled free-text subject, ready to be tested against trait names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectMatcher {
    canonical: String,
}

impl SubjectMatcher {
    pub fn new(subject: &str) -> Self {
        SubjectMatcher {
            canonical: canonical(subject),
        }
    }

    /// The canonical spelling of the subject.
    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    /// How specific the subject is; longer subjects name narrower traits.
    /// Used to decide which of two matching memories wins.
    pub fn specificity(&self) -> usize {
        self.canonical.chars().count()
    }

    /// True when the subject equals a run of whole words of `name`.
    pub fn matches(&self, name: &str) -> bool {
        if self.canonical.is_empty() {
            return false;
        }
        let words = words(name);
        (0..words.len()).any(|start| self.matches_run_from(&words, start))
    }

    /// Tests every run of consecutive words beginning at `start`. Trait
    /// names have a handful of words, so trying all runs is cheap.
    fn matches_run_from(&self, words: &[String], start: usize) -> bool {
        let mut run = String::new();
        words[start..].iter().any(|word| {
            run.push_str(word);
            fold(run.clone()) == self.canonical
        })
    }
}

/// One trait of one app.
#[derive(Debug, Clone, PartialEq)]
pub struct AppTrait {
    /// Canonical spelling; the identity of the trait.
    pub key: String,
    /// The name as the store spells it, for display.
    pub name: String,
    pub kind: TraitKind,
    /// How central the trait is to this app, 0.0..=1.0. Zero for traits
    /// that are only matched against memories and never count as taste
    /// evidence (publishers, platform features).
    pub weight: f64,
}

/// Weight of the tag at `rank` (0 is the most relevant tag).
pub fn tag_rank_weight(rank: usize) -> f64 {
    1.0 / (1.0 + rank as f64 / TAG_RANK_HALF)
}

/// True for store features that describe how a game is played.
fn is_play_style_feature(key: &str) -> bool {
    PLAY_STYLE_FEATURE_STEMS
        .iter()
        .any(|stem| key.contains(stem))
}

/// Extracts the traits of an app, strongest vocabulary first.
///
/// When two vocabularies name the same trait, the first occurrence gives
/// the display name and kind and the largest weight wins. Publishers and
/// platform features are returned with weight zero: memories may name them
/// ("avoid Ubisoft", "avoid In-App Purchases"), but they are not taste
/// evidence.
pub fn extract(app: &StoreApp) -> Vec<AppTrait> {
    let mut traits: Vec<AppTrait> = Vec::new();
    let tags = app.tags.iter().take(MAX_TAGS).enumerate();
    for (rank, tag) in tags {
        push(&mut traits, tag, TraitKind::Tag, tag_rank_weight(rank));
    }
    for genre in &app.genres {
        push(&mut traits, genre, TraitKind::Genre, GENRE_WEIGHT);
    }
    for feature in &app.features {
        let weight = if is_play_style_feature(&canonical(feature)) {
            FEATURE_WEIGHT
        } else {
            0.0
        };
        push(&mut traits, feature, TraitKind::Feature, weight);
    }
    for developer in &app.developers {
        push(
            &mut traits,
            developer,
            TraitKind::Developer,
            DEVELOPER_WEIGHT,
        );
    }
    for publisher in &app.publishers {
        push(&mut traits, publisher, TraitKind::Developer, 0.0);
    }
    traits
}

fn push(traits: &mut Vec<AppTrait>, name: &str, kind: TraitKind, weight: f64) {
    let key = canonical(name);
    if key.is_empty() {
        return;
    }
    match traits.iter_mut().find(|existing| existing.key == key) {
        Some(existing) => existing.weight = existing.weight.max(weight),
        None => traits.push(AppTrait {
            key,
            name: name.trim().to_owned(),
            kind,
            weight,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::store_app;

    fn matches(subject: &str, name: &str) -> bool {
        SubjectMatcher::new(subject).matches(name)
    }

    #[test]
    fn spelling_variants_match() {
        assert!(matches("roguelike", "Roguelike"));
        assert!(matches("roguelike", "Rogue-like"));
        assert!(matches("roguelike", "Rogue Like"));
        assert!(matches("Rogue-like", "roguelike"));
        assert!(matches("coop", "Co-op"));
        assert!(matches("co-op", "Online Co-Op"));
        assert!(matches("souls like", "Souls-like"));
        assert!(matches("single player", "Single-player"));
        assert!(matches("Singleplayer", "Single-player"));
    }

    #[test]
    fn subjects_match_whole_words_of_longer_traits() {
        assert!(matches("roguelike", "Action Roguelike"));
        assert!(matches("horror", "Psychological Horror"));
        assert!(matches("strategy", "Turn-Based Strategy"));
        assert!(matches("fromsoftware", "FromSoftware, Inc."));
        assert!(matches("turn based", "Turn-Based Strategy"));
    }

    #[test]
    fn plurals_and_aliases_fold() {
        assert!(matches("roguelikes", "Roguelike"));
        assert!(matches("shooters", "Shooter"));
        assert!(matches("dinosaur", "Dinosaurs"));
        assert!(matches("cooperative", "Co-op"));
        assert!(matches("science fiction", "Sci-fi"));
        assert!(matches("role-playing game", "RPG"));
        assert!(matches("massively multiplayer", "MMO"));
        assert!(matches("mmo", "Massively Multiplayer"));
        assert!(matches("first person shooter", "FPS"));
    }

    #[test]
    fn matching_stays_predictable() {
        // No substring matches inside a word.
        assert!(!matches("rpg", "JRPG"));
        assert!(!matches("rogue", "Roguelike"));
        assert!(!matches("action", "Action-Adventure"));
        // Near-genres stay distinct.
        assert!(!matches("roguelite", "Roguelike"));
        // A narrower subject does not match a broader trait.
        assert!(!matches("online co-op", "Co-op"));
        // Short acronyms are not treated as plurals.
        assert!(!matches("fp", "FPS"));
        assert!(!matches("", "Action"));
        assert!(!matches("!!!", "Action"));
    }

    #[test]
    fn extraction_weights_by_vocabulary_and_rank() {
        let mut app = store_app(1, "Game", &["Souls-like", "RPG", "Co-op"]);
        app.genres = vec!["RPG".into(), "Action".into()];
        app.features = vec!["Online Co-op".into(), "Steam Cloud".into(), "Co-op".into()];
        app.developers = vec!["FromSoftware".into()];
        app.publishers = vec!["FromSoftware".into(), "Bandai Namco".into()];
        let traits = extract(&app);
        let weight = |name: &str| {
            traits
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.weight)
                .expect("trait present")
        };
        assert_eq!(weight("Souls-like"), 1.0);
        assert_eq!(weight("RPG"), 0.8, "tag rank 1 beats the genre weight");
        assert_eq!(weight("Action"), 0.5);
        assert_eq!(weight("Online Co-op"), 0.3);
        assert_eq!(
            weight("Steam Cloud"),
            0.0,
            "platform plumbing is no evidence"
        );
        assert_eq!(weight("FromSoftware"), 0.5, "developer wins over publisher");
        assert_eq!(weight("Bandai Namco"), 0.0);
        // "RPG" and "Co-op" appear in two vocabularies but only once here.
        assert_eq!(traits.iter().filter(|t| t.key == "rpg").count(), 1);
        assert_eq!(traits.iter().filter(|t| t.key == "coop").count(), 1);
    }

    #[test]
    fn rank_weights_decay_smoothly() {
        assert_eq!(tag_rank_weight(0), 1.0);
        assert_eq!(tag_rank_weight(4), 0.5);
        assert!(tag_rank_weight(19) > 0.15 && tag_rank_weight(19) < 0.2);
    }
}
