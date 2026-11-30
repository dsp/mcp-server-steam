//! The taste model: what a user is drawn to, inferred from play history
//! and corrected by what they told us.
//!
//! # The formula
//!
//! **Evidence per game.** Each played game `g` contributes
//! `e_g = playtime(g) × recency(g)`, where
//!
//! - `playtime` is 0 under two hours (such a game is backlog, never
//!   evidence), `(hours / 100)^0.75` up to a hundred hours and
//!   `1 + ln(hours / 100)` beyond, capped at 5. That is 0.18 for 10 h,
//!   0.59 for 50 h, 1.0 for 100 h, 2.4 for 400 h and 4.7 for 4,000 h:
//!   hundreds of hours dominate a dozen, yet no single game is unbounded.
//! - `recency = 0.35 + 0.65 × 0.5^(years since last played / 2)`, or the
//!   neutral 0.675 when the last launch is unknown.
//! - Game feedback overrides: `Loved` lifts `e_g` to at least 1.0, `Liked`
//!   to at least 0.5; `Mixed` and `Disliked` set it to 0.
//!
//! **Raw strength per trait.** A game carries each of its traits with a
//! weight `w` (tag rank and vocabulary, see [`crate::traits`]). A game
//! vouches mostly for the traits that define it, so the weight enters
//! squared: `S_t = Σ e_g × w_{g,t}²`.
//!
//! **Strength per trait** is relative to the user's defining trait:
//! `S_ref` is the largest `S_t × info_t²` over all traits (see
//! informativeness below), so a tag that half the catalogue carries does
//! not set the bar for a genre. `strength_t = min(1, 1.5 × S_t / (S_t +
//! 0.5 × S_ref + 0.5))`. The trait where most hours went sits near 1, a
//! trait with a quarter of that evidence near 0.5, and the constant keeps
//! every strength low while there is little evidence at all.
//!
//! **Informativeness per trait** comes from how common the trait is in
//! the store catalogue, not in the user's library: `info_t = ln(1 / p_t)
//! / ln(1 / 0.03)` clipped to 0.05..=1, with `p_t` from the table
//! [`CATALOGUE_SHARE`] and 1.0 for every trait not listed. "Indie" and
//! "Singleplayer" sit on most of the catalogue and say almost nothing;
//! "Grand Strategy" or a studio's name say a lot. The table lists English
//! tag names only, which is the language the store metadata is requested
//! in.
//!
//! **Dislikes.** A `Disliked` game subtracts
//! `0.5 × w × info_t × max(0, 1 − E_t / 0.25)` from the strength of each
//! of its tags, where `E_t = Σ e_g` over the *other* games with that tag.
//! Tags the user demonstrably enjoys elsewhere are therefore untouched.
//!
//! **Fit of a candidate.** Over the candidate's traits, with
//! `N = Σ w × info² × (strength − expected)` and `D = Σ w × info²`,
//! `m = N / max(D, 3)` and `fit = 50 + 50 × tanh(2.25 × m)`.
//! Informativeness enters squared so that generic traits dilute nothing
//! and carry nothing: a game described only by "Action, Indie,
//! Singleplayer" has almost no mass, scores close to the neutral 50 and
//! is flagged as `thin`. The floor of 3 (about the mass of four
//! defining tags) means a candidate needs real evidence on informative
//! traits to score high.
//!
//! `expected = 0.15 × min(1, breadth / 10)`, where `breadth` is the
//! summed evidence with each game counting for at most 1. It is the
//! strength a trait has for a game the user would be indifferent to:
//! someone who played sixty games and no sports game has said something
//! about sports games, so traits without history count slightly against
//! a candidate; with four played games they do not. A developer the user
//! has no history with is left out altogether, because that is true of
//! nearly every candidate.
//!
//! A taste memory that matches the candidate replaces the matched traits
//! by one term of weight 2 and value +0.85 (love), +0.55 (like), −0.55
//! (dislike) or −1 (avoid, which also hard-blocks); nothing is
//! subtracted from a stated preference. A candidate without usable
//! traits scores a neutral 50 and is flagged as unknown.
//!
//! **The scored game is never its own evidence.** When the candidate is
//! itself among the played games, its contribution is removed from every
//! strength, from `S_ref` and from `breadth` before it is scored.
//! Together with the two-hour threshold this makes the fit of a game
//! depend only on the *other* games played, so it is the same wherever
//! it is computed.
//!
//! # Which memory governs a trait
//!
//! Any matching `Avoid` blocks, always. A longer, unrelated subject never
//! overrides it. The one exception is nesting: when two matching
//! subjects are nested ("horror" inside "survival horror"), the narrower
//! statement is the more deliberate one and replaces the broader one for
//! that game. Among the memories left, the most restrictive sentiment
//! governs each trait (avoid, dislike, love, like), then the most
//! recently updated. Of several live memories with the same subject only
//! the most recently updated one counts.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::ids::AppId;
use crate::library::{BACKLOG_MAX_MINUTES, by_name_then_id};
use crate::memory::{GameVerdict, Memory, MemoryId, Rule, Sentiment};
use crate::model::{AppKind, OwnedGame, StoreApp, UnixSeconds};
use crate::output::{
    Coverage, LibraryEntry, LibraryStats, SimilarPlayed, TasteMatch, TasteProfile, TraitAffinity,
    TraitKind, hours,
};
use crate::text;
use crate::traits::{AppTrait, SubjectMatcher, extract};

/// Playtime below which a game is no evidence at all, in minutes.
///
/// Two hours is Steam's refund window and the line this crate draws
/// between "backlog" and "played" everywhere else. Using the same line
/// here means a game is either a backlog candidate or taste evidence,
/// never both, so a candidate cannot vouch for itself.
pub const MIN_SIGNAL_MINUTES: u32 = BACKLOG_MAX_MINUTES;

/// Hours at which playtime evidence reaches 1.0. A hundred hours is well
/// past finishing most games: a deliberate, sustained choice.
const STRONG_SIGNAL_HOURS: f64 = 100.0;

/// Exponent of the curve below [`STRONG_SIGNAL_HOURS`]. Slightly concave:
/// twenty hours (a finished short game) is 0.3, not the 0.2 a straight
/// line would give, while two hours stay near zero.
const PLAYTIME_EXPONENT: f64 = 0.75;

/// Ceiling of playtime evidence, reached near 5,500 hours. Beyond a
/// hundred hours evidence grows with the logarithm, so 400 hours count
/// 2.4 times and 4,000 hours 4.7 times as much as 100.
const MAX_PLAYTIME_EVIDENCE: f64 = 5.0;

/// Years after which the time-dependent part of a game's evidence halves.
/// Tastes drift over years, not months; two years keeps last year's
/// favourites nearly intact while fading what was played six years ago.
const RECENCY_HALF_LIFE_YEARS: f64 = 2.0;

/// Share of evidence that never decays. A game someone sank 300 hours
/// into a decade ago still says something about them.
const RECENCY_FLOOR: f64 = 0.35;

/// Recency of a game whose last launch is unknown: the value at exactly
/// one half-life, which neither rewards nor punishes missing data.
const NEUTRAL_RECENCY: f64 = RECENCY_FLOOR + (1.0 - RECENCY_FLOOR) * 0.5;

/// Evidence of a game the user said they loved: the same as a hundred
/// recent hours, because an explicit statement outranks inference.
const LOVED_EVIDENCE: f64 = 1.0;

/// Evidence of a game the user said they liked: about forty recent hours.
const LIKED_EVIDENCE: f64 = 0.5;

/// How strongly strength is measured against the user's top trait (the
/// one with the largest evidence times squared informativeness, so that
/// "Multiplayer" on sixty games does not set the bar for "Grand
/// Strategy" on three). With 0.5, a trait holding a quarter of the top
/// trait's evidence has a strength of 0.5 and one holding a tenth about
/// 0.25.
const REFERENCE_SHARE: f64 = 0.5;

/// Absolute damping of strength, in units of evidence. Keeps the top
/// trait of a thin history (one game of twenty hours) near 0.4 instead of
/// 1.0; it stops mattering once a trait has a few hundred hours.
const STRENGTH_DAMPING: f64 = 0.5;

/// Informativeness from which a trait may be named in an explanation.
/// 0.45 is a trait found on about a fifth of the catalogue, such as
/// "Strategy"; anything more common ("Action", "Indie") is context, not
/// taste.
const SPECIFIC_INFO: f64 = 0.45;

/// Catalogue share at which informativeness reaches 1.0. Three percent:
/// most genre-defining tags ("Souls-like", "Grand Strategy") are rarer.
const RARE_SHARE: f64 = 0.03;

/// Lowest informativeness. Not zero, so that a game described only by
/// generic traits is still "known", if thinly.
const MIN_INFO: f64 = 0.05;

/// Approximate share of Steam games carrying a trait, by canonical key
/// ([`crate::traits::canonical`]), for the traits common enough to say
/// little about taste. Rounded from public tag counts; the exact values
/// matter little because only their logarithm is used. Every trait not
/// listed here is treated as specific (informativeness 1.0).
pub const CATALOGUE_SHARE: &[(&str, f64)] = &[
    ("indie", 0.65),
    ("singleplayer", 0.60),
    ("fullcontrollersupport", 0.50),
    ("partialcontrollersupport", 0.50),
    ("action", 0.45),
    ("casual", 0.40),
    ("adventure", 0.40),
    ("2d", 0.30),
    ("simulation", 0.20),
    ("strategy", 0.20),
    ("rpg", 0.20),
    ("multiplayer", 0.15),
    ("atmospheric", 0.15),
    ("puzzle", 0.15),
    ("3d", 0.15),
    ("pixelgraphic", 0.13),
    ("storyrich", 0.13),
    ("colorful", 0.13),
    ("fantasy", 0.12),
    ("exploration", 0.12),
    ("cute", 0.12),
    ("firstperson", 0.11),
    ("arcade", 0.10),
    ("earlyaccess", 0.10),
    ("funny", 0.10),
    ("shooter", 0.10),
    ("retro", 0.10),
    ("combat", 0.08),
    ("familyfriendly", 0.08),
    ("platformer", 0.08),
    ("horror", 0.08),
    ("scifi", 0.08),
    ("anime", 0.08),
    ("relaxing", 0.08),
    ("freetoplay", 0.08),
    ("pvp", 0.08),
    ("actionadventure", 0.07),
    ("femaleprotagonist", 0.07),
    ("thirdperson", 0.07),
    ("openworld", 0.07),
    ("stylized", 0.06),
    ("realistic", 0.06),
    ("difficult", 0.06),
    ("coop", 0.06),
    ("onlinecoop", 0.06),
    ("onlinepvp", 0.06),
    ("controller", 0.06),
    ("greatsoundtrack", 0.06),
    ("survival", 0.06),
    ("sandbox", 0.05),
    ("topdown", 0.05),
    ("oldschool", 0.05),
    ("minimalist", 0.05),
    ("linear", 0.05),
];

/// Strength removed from the top tag of a disliked game. Half the scale:
/// one bad experience is a real signal, but not proof about a genre.
const DISLIKED_GAME_PENALTY: f64 = 0.5;

/// Evidence in other games at which a tag is fully protected from a
/// disliked game's penalty: roughly one game played for fifteen recent
/// hours.
const PROTECTING_EVIDENCE: f64 = 0.25;

/// Value of a trait the user loves, likes, dislikes or avoids. Chosen so
/// that, with nothing else known about a game, a loved trait puts it at
/// about 85, a liked one at about 75 and a disliked one at about 25.
const LOVE_VALUE: f64 = 0.85;
const LIKE_VALUE: f64 = 0.55;
const DISLIKE_VALUE: f64 = -0.55;
const AVOID_VALUE: f64 = -1.0;

/// Weight of a matched taste memory inside a candidate, in units of "top
/// tags". Two makes a stated preference outweigh any single observed
/// trait while leaving room for the rest of the game to matter.
const MEMORY_WEIGHT: f64 = 2.0;

/// Least informative mass (`Σ w × info²`) a candidate is divided by,
/// about four defining tags. A candidate with less is scored as if the
/// rest were traits the user has no history with, so one coincidence or
/// a handful of generic tags cannot read as a match.
const MIN_FIT_MASS: f64 = 3.0;

/// Informative mass below which a fit is flagged as resting on too
/// little: fewer than two defining tags' worth.
const THIN_FIT_MASS: f64 = 1.5;

/// Steepness of the mapping from mean strength (above expectation, see
/// [`EXPECTED_STRENGTH`]) to the 0..=100 fit. With 2.25 and a broad
/// library, a candidate whose informative traits average 0.75 (a user's
/// core genre) scores about 94, one averaging 0.4 about 75, one
/// averaging 0.15 exactly 50 and one sharing nothing about 34.
const FIT_GAIN: f64 = 2.25;

/// Strength an informative trait is expected to have for a game this
/// user would be indifferent to, once the library is broad. Someone who
/// played sixty games and not one sports game has, by that, said
/// something about sports games: traits without history then count
/// slightly against a candidate instead of leaving it at the midpoint.
const EXPECTED_STRENGTH: f64 = 0.15;

/// Summed evidence (each game counting for at most 1.0) from which a
/// library is broad enough for [`EXPECTED_STRENGTH`] to apply in full:
/// ten favourites' worth. Below it the expectation shrinks in
/// proportion, so that four played games do not turn every unfamiliar
/// genre into a mismatch.
const BROAD_EVIDENCE: f64 = 10.0;

/// Fewest evidence games for a profile not to be called narrow. Below
/// three, any "pattern" is one or two games.
const MIN_EVIDENCE_GAMES: u32 = 3;

/// Least summed evidence for the model to be usable: one favourite with a
/// hundred recent hours, or several lesser ones. Each game counts for at
/// most 1.0 here, so the test asks "is there a favourite's worth of
/// play", not "how many hours".
const MIN_TOTAL_EVIDENCE: f64 = 1.0;

/// Strength from which a trait is reported as liked for a candidate.
const LIKED_TRAIT_MIN: f64 = 0.15;

/// Strength below which a trait is reported as disliked.
const DISLIKED_TRAIT_MAX: f64 = -0.05;

/// Least similarity for a played game to be offered as "similar".
const MIN_SIMILARITY: f64 = 0.25;

/// Least similarity for a backlog game to count as "you already own
/// something like this". Stricter, because it argues against a purchase.
const MIN_BACKLOG_SIMILARITY: f64 = 0.35;

/// How many traits a fit explanation and a similarity name.
const EXPLAINED_TRAITS: usize = 5;
const SHARED_TRAITS: usize = 4;

/// Sizes of the rendered profile.
const PROFILE_DEFINING_GAMES: usize = 8;
const PROFILE_DISLIKES: usize = 15;
const PROFILE_MIN_SCORE: f64 = 0.05;
/// Profile score of a liked (negated: disliked) subject without history.
const PROFILE_LIKE_SCORE: f64 = 0.6;

/// Evidence a game played for `minutes` provides, before recency.
pub fn playtime_evidence(minutes: u32) -> f64 {
    if minutes < MIN_SIGNAL_MINUTES {
        return 0.0;
    }
    let share = f64::from(minutes) / 60.0 / STRONG_SIGNAL_HOURS;
    if share <= 1.0 {
        share.powf(PLAYTIME_EXPONENT)
    } else {
        (1.0 + share.ln()).min(MAX_PLAYTIME_EVIDENCE)
    }
}

/// How much a game still says about current taste, 0.35..=1.0.
fn recency(game: &OwnedGame, now: UnixSeconds) -> f64 {
    if game.playtime_2weeks_minutes > 0 {
        return 1.0;
    }
    let Some(last_played) = game.last_played else {
        return NEUTRAL_RECENCY;
    };
    let years = now.saturating_sub(last_played).max(0) as f64 / (365.25 * text::DAY as f64);
    RECENCY_FLOOR + (1.0 - RECENCY_FLOOR) * 0.5_f64.powf(years / RECENCY_HALF_LIFE_YEARS)
}

/// How much a trait tells games apart, 0.05..=1.0, from how common it is
/// in the store catalogue. Independent of the user's library, so that a
/// library of nothing but strategy games does not make "Grand Strategy"
/// look generic, and so that a fit does not depend on which other games
/// happen to be in hand.
pub fn informativeness(key: &str) -> f64 {
    let Some((_, share)) = CATALOGUE_SHARE.iter().find(|(name, _)| *name == key) else {
        return 1.0;
    };
    ((1.0 / share).ln() / (1.0 / RARE_SHARE).ln()).clamp(MIN_INFO, 1.0)
}

/// `strength_t` before penalties, from `S_t` and the reference `S_ref`.
fn relative_strength(weighted: f64, reference: f64) -> f64 {
    if weighted <= 0.0 {
        return 0.0;
    }
    let scaled = (1.0 + REFERENCE_SHARE) * weighted
        / (weighted + REFERENCE_SHARE * reference + STRENGTH_DAMPING);
    scaled.min(1.0)
}

fn sentiment_value(sentiment: Sentiment) -> f64 {
    match sentiment {
        Sentiment::Love => LOVE_VALUE,
        Sentiment::Like => LIKE_VALUE,
        Sentiment::Dislike => DISLIKE_VALUE,
        Sentiment::Avoid => AVOID_VALUE,
    }
}

/// Order in which memories govern a trait: the most restrictive first.
fn severity(sentiment: Sentiment) -> u8 {
    match sentiment {
        Sentiment::Avoid => 3,
        Sentiment::Dislike => 2,
        Sentiment::Love => 1,
        Sentiment::Like => 0,
    }
}

/// A compiled `Rule::Taste` memory.
#[derive(Debug, Clone)]
struct TasteRule {
    matcher: SubjectMatcher,
    subject: String,
    sentiment: Sentiment,
    memory_id: MemoryId,
    updated_at: UnixSeconds,
}

/// A compiled `Rule::GameFeedback` memory.
#[derive(Debug, Clone)]
struct Feedback {
    verdict: GameVerdict,
    memory_id: MemoryId,
}

/// One owned (or explicitly rated) game with store metadata.
#[derive(Debug, Clone)]
struct GameEvidence {
    game: OwnedGame,
    owned: bool,
    is_game: bool,
    evidence: f64,
    /// True when feedback, not playtime, set the evidence.
    boosted: bool,
    traits: Vec<AppTrait>,
    vector: TraitVector,
}

impl GameEvidence {
    /// What this game adds to `S_t` of the trait `key`.
    fn contribution(&self, key: &str) -> f64 {
        self.traits
            .iter()
            .find(|t| t.key == key)
            .map_or(0.0, |t| self.evidence * t.weight * t.weight)
    }
}

/// `S_ref`: the largest raw strength times squared informativeness of
/// any trait, optionally with one game's contribution removed. The
/// squared informativeness is the weight a trait has in a fit, so the
/// reference is the trait that matters most there: a user's defining
/// genre, not a tag that half the catalogue carries.
fn reference_strength(traits: &BTreeMap<String, TraitStat>, without: Option<&GameEvidence>) -> f64 {
    traits
        .iter()
        .map(|(key, stat)| {
            let own = without.map_or(0.0, |game| game.contribution(key));
            (stat.weighted - own).max(0.0) * stat.info * stat.info
        })
        .fold(0.0, f64::max)
}

/// An app's traits as a weighted set: weight times informativeness.
fn vector_of(traits: &[AppTrait]) -> TraitVector {
    let mut entries: Vec<(String, String, f64)> = traits
        .iter()
        .filter(|t| t.weight > 0.0)
        .map(|t| {
            (
                t.key.clone(),
                t.name.clone(),
                t.weight * informativeness(&t.key),
            )
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    TraitVector { entries }
}

/// What play history says about one trait.
#[derive(Debug, Clone)]
struct TraitStat {
    name: String,
    kind: TraitKind,
    /// `S_t`: evidence weighted by how central the trait is to each game.
    weighted: f64,
    /// `E_t`: plain evidence of the games carrying the trait.
    evidence: f64,
    games: u32,
    minutes: u64,
    examples: Vec<(u32, String)>,
    penalty: f64,
    penalty_memory: Option<MemoryId>,
    /// Feedback memories that raised the evidence of a game with this trait.
    boosted_by: Vec<MemoryId>,
    info: f64,
    strength: f64,
}

impl TraitStat {
    fn new(source: &AppTrait) -> Self {
        TraitStat {
            name: source.name.clone(),
            kind: source.kind,
            weighted: 0.0,
            evidence: 0.0,
            games: 0,
            minutes: 0,
            examples: Vec::new(),
            penalty: 0.0,
            penalty_memory: None,
            boosted_by: Vec::new(),
            info: informativeness(&source.key),
            strength: 0.0,
        }
    }

    /// The trait's strength given a raw strength `weighted` and the
    /// reference, after penalties.
    fn strength_from(&self, weighted: f64, reference: f64) -> f64 {
        (relative_strength(weighted, reference) - self.penalty).clamp(-1.0, 1.0)
    }

    /// The trait's standing in the profile: positive strength scaled by
    /// informativeness, or the (already scaled) negative strength.
    fn affinity(&self) -> f64 {
        if self.strength >= 0.0 {
            self.strength * self.info
        } else {
            self.strength
        }
    }
}

/// An app's traits as a weighted set, for similarity.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TraitVector {
    /// `(canonical key, display name, weight × informativeness)`, by key.
    entries: Vec<(String, String, f64)>,
}

impl TraitVector {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Weighted Jaccard similarity in 0.0..=1.0: the overlap of the two
    /// trait sets, each trait counted by how central and how informative
    /// it is. Two games sharing only "Singleplayer" are barely similar;
    /// two sharing their top three tags are very similar.
    pub fn similarity(&self, other: &TraitVector) -> f64 {
        let (mut shared, mut total) = (0.0, 0.0);
        self.merge(other, |_, mine, theirs| {
            shared += mine.min(theirs);
            total += mine.max(theirs);
        });
        if total > 0.0 { shared / total } else { 0.0 }
    }

    /// Display names of the traits both have, most significant first.
    pub fn shared(&self, other: &TraitVector, limit: usize) -> Vec<String> {
        let mut common: Vec<(f64, &str)> = Vec::new();
        self.merge(other, |name, mine, theirs| {
            if mine > 0.0 && theirs > 0.0 {
                common.push((mine.min(theirs), name));
            }
        });
        common.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        common
            .into_iter()
            .take(limit)
            .map(|(_, name)| name.to_owned())
            .collect()
    }

    /// Walks both key-sorted vectors once, calling `visit` with each
    /// trait's weight on either side (0.0 when absent).
    fn merge<'a>(&'a self, other: &'a TraitVector, mut visit: impl FnMut(&'a str, f64, f64)) {
        let (mut left, mut right) = (
            self.entries.iter().peekable(),
            other.entries.iter().peekable(),
        );
        loop {
            let order = match (left.peek(), right.peek()) {
                (Some(a), Some(b)) => a.0.cmp(&b.0),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => return,
            };
            let mine = (order != Ordering::Greater).then(|| left.next()).flatten();
            let theirs = (order != Ordering::Less).then(|| right.next()).flatten();
            let name = mine.or(theirs).map_or("", |entry| entry.1.as_str());
            visit(
                name,
                mine.map_or(0.0, |entry| entry.2),
                theirs.map_or(0.0, |entry| entry.2),
            );
        }
    }
}

/// A memory that raised or lowered a candidate through one of its traits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEffect {
    pub memory_id: MemoryId,
    /// The candidate's trait the memory matched, as the store spells it.
    pub trait_name: String,
    pub sentiment: Sentiment,
}

/// A memory that forbids recommending a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub memory_id: MemoryId,
    /// One factual sentence saying what the memory objects to.
    pub reason: String,
}

/// How well a candidate fits, with the evidence behind the number.
#[derive(Debug, Clone, PartialEq)]
pub struct FitScore {
    /// 0..=100; 50 is neutral.
    pub score: u8,
    /// What the score would be without the `Avoid` memories that block
    /// the candidate: how strong a match is being withheld. Equal to
    /// `score` when no `Avoid` memory matched.
    pub unblocked_score: u8,
    /// False when the candidate has no usable traits, so the score is the
    /// neutral default rather than a judgement.
    pub known: bool,
    /// True when the score rests on too little: the candidate has less
    /// than two defining tags' worth of informative traits and no taste
    /// memory matched it. Such a score is close to neutral by design and
    /// must not be presented as a judgement of fit.
    pub thin: bool,
    /// Traits that raised the score, strongest first.
    pub liked_traits: Vec<String>,
    /// Traits that lowered the score, strongest first.
    pub disliked_traits: Vec<String>,
    /// Every memory that influenced the score or blocks the candidate.
    pub memory_ids: Vec<MemoryId>,
    /// Taste memories that matched, with the trait they matched.
    pub memory_effects: Vec<MemoryEffect>,
    /// Set when a memory forbids recommending the candidate.
    pub blocked: Option<Block>,
}

/// A user's taste, ready to score candidates.
#[derive(Debug, Clone)]
pub struct TasteModel {
    now: UnixSeconds,
    games: Vec<GameEvidence>,
    traits: BTreeMap<String, TraitStat>,
    /// `S_ref`: the raw strength of the user's strongest specific trait.
    reference: f64,
    /// Most restrictive first, so the first rule that governs a trait is
    /// the one that wins. One rule per subject.
    rules: Vec<TasteRule>,
    feedback: BTreeMap<AppId, Feedback>,
    evidence_games: u32,
    total_evidence: f64,
    played_games: u32,
    played_with_metadata: u32,
    played_minutes: u64,
    covered_minutes: u64,
}

/// How a list of games opens the caveat that says it could not be ranked
/// by taste. The sentence goes on with what the ranking used instead.
pub const NO_TASTE: &str = "Play history is unavailable or too small to infer taste";

impl TasteModel {
    /// Builds the model.
    ///
    /// `apps` is whatever store metadata is at hand: for played games it
    /// is the evidence, for backlog games it enables
    /// [`TasteModel::similar_in_backlog`], and for games named by feedback
    /// memories it lets a loved game count even when it is not owned.
    /// Owned games without metadata are simply not evidence. Expired
    /// memories are ignored.
    pub fn build(
        owned: &[OwnedGame],
        apps: &[StoreApp],
        memories: &[Memory],
        now: UnixSeconds,
    ) -> Self {
        let (rules, feedback) = compile_memories(memories, now);
        let metadata: BTreeMap<AppId, &StoreApp> = apps.iter().map(|a| (a.app_id, a)).collect();
        let mut games = collect_games(owned, &metadata, &feedback, now);
        let evidence_games = games.iter().filter(|g| g.evidence > 0.0).count() as u32;
        let mut traits = accumulate(&games, &feedback);
        apply_dislikes(&mut traits, &games, &feedback);
        let reference = reference_strength(&traits, None);
        for stat in traits.values_mut() {
            stat.strength = stat.strength_from(stat.weighted, reference);
            stat.examples
                .sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            stat.examples.truncate(3);
        }

        let played = || owned.iter().filter(|g| g.is_played());
        let covered = || played().filter(|g| metadata.contains_key(&g.app_id));
        let mut model = TasteModel {
            now,
            total_evidence: games.iter().map(|g| g.evidence.min(1.0)).sum(),
            played_games: played().count() as u32,
            played_with_metadata: covered().count() as u32,
            played_minutes: played().map(|g| u64::from(g.playtime_minutes)).sum(),
            covered_minutes: covered().map(|g| u64::from(g.playtime_minutes)).sum(),
            games: Vec::new(),
            traits,
            reference,
            rules,
            feedback,
            evidence_games,
        };
        for game in &mut games {
            game.vector = vector_of(&game.traits);
        }
        model.games = games;
        model
    }

    /// True when play history is rich enough to judge candidates by: a
    /// favourite's worth of play in total (see [`MIN_TOTAL_EVIDENCE`]).
    ///
    /// A private or empty library is not, nor is one game played for an
    /// afternoon. Thousands of hours in a single game are: that profile is
    /// usable but [narrow](TasteModel::is_narrow). Memories still apply
    /// to scores from an unusable model, but callers should not present
    /// those scores as knowledge of the user's taste.
    pub fn is_usable(&self) -> bool {
        self.total_evidence >= MIN_TOTAL_EVIDENCE
    }

    /// True when a usable profile rests on one or two games only. The
    /// fit is then real but one-sided, and callers should say so rather
    /// than call the library too small.
    pub fn is_narrow(&self) -> bool {
        self.is_usable() && self.evidence_games < MIN_EVIDENCE_GAMES
    }

    /// Number of games that count as evidence.
    pub fn evidence_games(&self) -> u32 {
        self.evidence_games
    }

    /// The user's saved verdict on one app, with the memory that holds it.
    pub fn feedback(&self, app: AppId) -> Option<(GameVerdict, &MemoryId)> {
        self.feedback
            .get(&app)
            .map(|feedback| (feedback.verdict, &feedback.memory_id))
    }

    /// The app's traits as a weighted set, for [`TraitVector::similarity`].
    pub fn vector(&self, app: &StoreApp) -> TraitVector {
        vector_of(&extract(app))
    }

    /// The taste memories in force for something with these trait names:
    /// every rule that matches one of them, minus the rules overridden by
    /// a narrower matching rule. Indexes into `rules`, in winning order.
    ///
    /// A rule is overridden only by nesting: "horror" gives way to
    /// "survival horror" on a game that has both, because the narrower
    /// subject is the more deliberate statement about exactly that kind
    /// of game. Subjects that merely happen to be longer never override
    /// anything: "online" does not weaken an avoided "co-op".
    fn rules_in_force<'n>(&self, names: impl IntoIterator<Item = &'n str>) -> Vec<usize> {
        let mut matched = vec![false; self.rules.len()];
        for name in names {
            for (index, rule) in self.rules.iter().enumerate() {
                matched[index] = matched[index] || rule.matcher.matches(name);
            }
        }
        let narrower_matched = |broad: &TasteRule| {
            self.rules.iter().zip(&matched).any(|(narrow, hit)| {
                *hit && narrow.matcher.canonical() != broad.matcher.canonical()
                    && broad.matcher.matches(&narrow.subject)
            })
        };
        (0..self.rules.len())
            .filter(|&index| matched[index] && !narrower_matched(&self.rules[index]))
            .collect()
    }

    /// The memory that governs one trait name among the rules in force.
    fn governing(&self, name: &str, in_force: &[usize]) -> Option<usize> {
        in_force
            .iter()
            .copied()
            .find(|&index| self.rules[index].matcher.matches(name))
    }

    /// True when some taste memory matches the name at all, in force or
    /// overridden. Such a trait is never scored from play history.
    fn is_remembered(&self, name: &str) -> bool {
        self.rules.iter().any(|rule| rule.matcher.matches(name))
    }

    /// The memory that governs a trait seen on its own, for the profile.
    fn rule_for_trait(&self, name: &str) -> Option<usize> {
        self.governing(name, &self.rules_in_force([name]))
    }

    /// Scores how well a candidate fits the user's taste.
    ///
    /// When the candidate is itself one of the played games, its own
    /// contribution is left out: a game is never evidence for itself.
    pub fn score(&self, app: &StoreApp) -> FitScore {
        let traits = extract(app);
        let in_force = self.rules_in_force(traits.iter().map(|t| t.name.as_str()));
        let own = self
            .games
            .iter()
            .find(|g| g.game.app_id == app.app_id && g.evidence > 0.0);
        let reference = match own {
            Some(own) => reference_strength(&self.traits, Some(own)),
            None => self.reference,
        };
        // Leaving the candidate out applies to the breadth as well.
        let breadth = self.total_evidence - own.map_or(0.0, |own| own.evidence.min(1.0));
        let mut tally = FitTally {
            expected: EXPECTED_STRENGTH * (breadth / BROAD_EVIDENCE).clamp(0.0, 1.0),
            ..FitTally::default()
        };
        for candidate in &traits {
            let strength = self.strength_without(&candidate.key, own, reference);
            // Nearly every candidate is by a developer the user has
            // never played: that is no evidence either way. A developer
            // counts only when there is history with it.
            let unknown_developer = candidate.kind == TraitKind::Developer && strength == 0.0;
            match self.governing(&candidate.name, &in_force) {
                Some(rule) => tally.add_matched(rule, candidate, strength),
                None if candidate.weight > 0.0
                    && !unknown_developer
                    && !self.is_remembered(&candidate.name) =>
                {
                    tally.add_observed(candidate, strength, self.traits.get(&candidate.key));
                }
                None => {}
            }
        }
        tally.finish(app, self)
    }

    /// Strength of a trait with the evidence of `own` removed.
    fn strength_without(&self, key: &str, own: Option<&GameEvidence>, reference: f64) -> f64 {
        let Some(stat) = self.traits.get(key) else {
            return 0.0;
        };
        match own {
            None => stat.strength,
            Some(own) => stat.strength_from(stat.weighted - own.contribution(key), reference),
        }
    }

    /// The played games most like the candidate, best first.
    ///
    /// Ranked by similarity scaled by how much the user played the game:
    /// a close match they spent 80 hours in explains a recommendation
    /// better than a marginally closer one they tried for an hour.
    pub fn similar_played(&self, app: &StoreApp, limit: usize) -> Vec<SimilarPlayed> {
        let vector = self.vector(app);
        let mut similar: Vec<(f64, &GameEvidence)> = self
            .games
            .iter()
            .filter(|g| g.evidence > 0.0 && g.game.app_id != app.app_id)
            .map(|g| (vector.similarity(&g.vector), g))
            .filter(|(similarity, _)| *similarity >= MIN_SIMILARITY)
            .map(|(similarity, g)| (similarity * (0.4 + 0.6 * g.evidence.min(1.0)), g))
            .collect();
        similar.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| by_name_then_id(&a.1.game, &b.1.game))
        });
        similar
            .into_iter()
            .take(limit)
            .map(|(_, g)| SimilarPlayed {
                app_id: g.game.app_id,
                name: g.game.name.clone(),
                playtime_hours: hours(g.game.playtime_minutes),
                shared_traits: vector.shared(&g.vector, SHARED_TRAITS),
            })
            .collect()
    }

    /// Games like the candidate that the user owns but has not, or
    /// barely, played. Needs metadata for backlog games in `apps` at build
    /// time; without it the list is empty, never wrong.
    pub fn similar_in_backlog(&self, app: &StoreApp, limit: usize) -> Vec<LibraryEntry> {
        let vector = self.vector(app);
        let mut similar: Vec<(f64, &GameEvidence)> = self
            .games
            .iter()
            .filter(|g| g.owned && g.is_game && g.game.app_id != app.app_id)
            .filter(|g| g.game.playtime_minutes < BACKLOG_MAX_MINUTES)
            .filter(|g| !self.feedback.contains_key(&g.game.app_id))
            .map(|g| (vector.similarity(&g.vector), g))
            .filter(|(similarity, _)| *similarity >= MIN_BACKLOG_SIMILARITY)
            .collect();
        similar.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| by_name_then_id(&a.1.game, &b.1.game))
        });
        similar
            .into_iter()
            .take(limit)
            .map(|(_, g)| LibraryEntry::from(&g.game))
            .collect()
    }

    /// Everything about a candidate's fit in the output shape.
    pub fn taste_match(&self, app: &StoreApp) -> TasteMatch {
        let fit = self.score(app);
        TasteMatch {
            score: fit.score,
            liked_traits: fit.liked_traits,
            disliked_traits: fit.disliked_traits,
            similar_played: self.similar_played(app, 3),
            similar_in_backlog: self.similar_in_backlog(app, 3),
        }
    }

    /// How much of the library the model is based on. `complete` is the
    /// caller's knowledge of whether every played game was looked up.
    pub fn coverage(&self, complete: bool) -> Coverage {
        let hours_covered = if self.played_minutes == 0 {
            0.0
        } else {
            self.covered_minutes as f64 / self.played_minutes as f64
        };
        Coverage {
            played_games: self.played_games,
            games_with_metadata: self.played_with_metadata,
            hours_covered: (hours_covered * 1000.0).round() / 1000.0,
            complete,
            sampled: None,
        }
    }

    /// Renders the model for display.
    ///
    /// Each taste memory appears once, under the name of the strongest
    /// trait it governs (or its own subject when history has none), so a
    /// memory about "co-op" does not list four co-op variants. At most
    /// `limit` likes are returned; memories always make the cut.
    pub fn profile(&self, stats: LibraryStats, complete: bool, limit: usize) -> TasteProfile {
        // Compute the strongest governed trait for every taste rule in a
        // single pass over `self.traits` (O(R * T) instead of O(R^2 * T)).
        let mut best_for_rule: Vec<Option<&TraitStat>> = vec![None; self.rules.len()];
        let mut history_likes = Vec::new();
        let mut history_dislikes = Vec::new();
        for stat in self.traits.values() {
            if let Some(index) = self.rule_for_trait(&stat.name) {
                if stat.games > 0 {
                    let slot = &mut best_for_rule[index];
                    let better = match *slot {
                        None => true,
                        Some(current) => {
                            stat.weighted
                                .total_cmp(&current.weighted)
                                .then_with(|| current.name.cmp(&stat.name))
                                == Ordering::Greater
                        }
                    };
                    if better {
                        *slot = Some(stat);
                    }
                }
                continue;
            }
            if self.is_remembered(&stat.name) {
                continue;
            }
            let entry = history_affinity(stat);
            if entry.score >= PROFILE_MIN_SCORE && stat.games > 0 {
                history_likes.push(entry);
            } else if entry.score <= -PROFILE_MIN_SCORE {
                history_dislikes.push(entry);
            }
        }

        let mut likes = Vec::new();
        let mut dislikes = Vec::new();
        for (index, governed) in best_for_rule.into_iter().enumerate() {
            let entry = self.rule_affinity(index, governed);
            if entry.score > 0.0 {
                likes.push(entry);
            } else {
                dislikes.push(entry);
            }
        }
        let remembered = likes.len();
        likes.extend(history_likes);
        dislikes.extend(history_dislikes);
        sort_affinities(&mut likes[remembered..], true);
        likes = cap_by_kind(likes, remembered, limit);
        sort_affinities(&mut likes, true);
        sort_affinities(&mut dislikes, false);
        dislikes.truncate(PROFILE_DISLIKES);

        TasteProfile {
            generated_at: self.now,
            coverage: self.coverage(complete),
            likes,
            dislikes,
            defining_games: self.defining_games(),
            stats,
            memories_applied: self.memories_applied(),
            degraded: false,
            store_gaps: None,
            caveats: Vec::new(),
        }
    }

    /// The profile entry of one taste memory.
    fn rule_affinity(&self, index: usize, governed: Option<&TraitStat>) -> TraitAffinity {
        let rule = &self.rules[index];
        let history = governed.map_or(0.0, TraitStat::affinity);
        // The profile shows stated preferences on its own fixed scale
        // (−1, −0.6, 0.6, 1); the values used inside a fit differ.
        let score = match rule.sentiment {
            Sentiment::Love => 1.0,
            Sentiment::Like => PROFILE_LIKE_SCORE.max(history),
            Sentiment::Dislike => -PROFILE_LIKE_SCORE,
            Sentiment::Avoid => -1.0,
        };
        let mut entry = governed.map_or_else(
            || TraitAffinity {
                name: rule.subject.clone(),
                kind: TraitKind::Tag,
                score: 0.0,
                hours: 0.0,
                games: 0,
                examples: Vec::new(),
                memory_id: None,
            },
            history_affinity,
        );
        entry.score = round2(score);
        entry.memory_id = Some(rule.memory_id.clone());
        entry
    }

    fn defining_games(&self) -> Vec<LibraryEntry> {
        let mut games: Vec<&GameEvidence> =
            self.games.iter().filter(|g| g.evidence > 0.0).collect();
        games.sort_by(|a, b| {
            b.evidence
                .total_cmp(&a.evidence)
                .then_with(|| b.game.playtime_minutes.cmp(&a.game.playtime_minutes))
                .then_with(|| by_name_then_id(&a.game, &b.game))
        });
        games
            .into_iter()
            .take(PROFILE_DEFINING_GAMES)
            .map(|g| LibraryEntry::from(&g.game))
            .collect()
    }

    /// Ids of the memories that changed the model: every taste memory,
    /// and feedback on games whose metadata was available.
    fn memories_applied(&self) -> Vec<MemoryId> {
        let known: Vec<AppId> = self.games.iter().map(|g| g.game.app_id).collect();
        let feedback = self
            .feedback
            .iter()
            .filter(|(app, f)| f.verdict != GameVerdict::NotInterested && known.contains(app))
            .map(|(_, f)| f.memory_id.clone());
        let mut ids: Vec<MemoryId> = self
            .rules
            .iter()
            .map(|rule| rule.memory_id.clone())
            .chain(feedback)
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }
}

/// Running sums of one candidate's fit.
#[derive(Default)]
struct FitTally {
    /// Strength a trait scored from history is measured against.
    expected: f64,
    numerator: f64,
    denominator: f64,
    /// `(contribution, name, memories)` of traits scored from history.
    observed: Vec<(f64, String, Vec<MemoryId>)>,
    /// Per winning rule: the best-placed matched trait and its strength.
    matched: BTreeMap<usize, (f64, String, f64)>,
    /// Weighted value of the matched `Avoid` memories, kept apart so the
    /// fit can also be stated without them.
    avoided: f64,
}

impl FitTally {
    fn add_observed(&mut self, candidate: &AppTrait, strength: f64, stat: Option<&TraitStat>) {
        let info = informativeness(&candidate.key);
        let weight = candidate.weight * info * info;
        self.numerator += weight * (strength - self.expected);
        self.denominator += weight;
        // Generic traits count (a little) but are never given as a reason:
        // "shares Indie, Singleplayer" explains nothing.
        if info < SPECIFIC_INFO {
            return;
        }
        let memories = match stat {
            Some(s) if strength >= LIKED_TRAIT_MIN => s.boosted_by.clone(),
            Some(s) if strength <= DISLIKED_TRAIT_MAX => s.penalty_memory.iter().cloned().collect(),
            _ => return,
        };
        self.observed
            .push((weight * strength, candidate.name.clone(), memories));
    }

    fn add_matched(&mut self, rule: usize, candidate: &AppTrait, strength: f64) {
        let entry = self
            .matched
            .entry(rule)
            .or_insert_with(|| (candidate.weight, candidate.name.clone(), strength));
        if candidate.weight > entry.0 {
            (entry.0, entry.1) = (candidate.weight, candidate.name.clone());
        }
        entry.2 = entry.2.max(strength);
    }

    fn finish(mut self, app: &StoreApp, model: &TasteModel) -> FitScore {
        let mut fit = FitScore {
            score: 50,
            unblocked_score: 50,
            known: false,
            thin: false,
            liked_traits: Vec::new(),
            disliked_traits: Vec::new(),
            memory_ids: Vec::new(),
            memory_effects: Vec::new(),
            blocked: app_block(app, model),
        };
        for (index, (_, name, strength)) in std::mem::take(&mut self.matched) {
            let rule = &model.rules[index];
            let value = match rule.sentiment {
                Sentiment::Like => LIKE_VALUE.max(strength),
                other => sentiment_value(other),
            };
            self.numerator += MEMORY_WEIGHT * value;
            self.denominator += MEMORY_WEIGHT;
            if rule.sentiment == Sentiment::Avoid {
                self.avoided += MEMORY_WEIGHT;
            }
            if value > 0.0 {
                fit.liked_traits.push(name.clone());
            } else {
                fit.disliked_traits.push(name.clone());
            }
            if rule.sentiment == Sentiment::Avoid && fit.blocked.is_none() {
                fit.blocked = Some(Block {
                    memory_id: rule.memory_id.clone(),
                    reason: format!("Has the trait \"{name}\", which you asked to avoid."),
                });
            }
            fit.memory_effects.push(MemoryEffect {
                memory_id: rule.memory_id.clone(),
                trait_name: name,
                sentiment: rule.sentiment,
            });
        }
        self.explain_observed(&mut fit);
        fit.memory_ids
            .extend(fit.memory_effects.iter().map(|e| e.memory_id.clone()));
        fit.memory_ids
            .extend(model.feedback(app.app_id).map(|(_, id)| id.clone()));
        fit.memory_ids.sort();
        fit.memory_ids.dedup();

        fit.known = self.denominator > 0.0;
        fit.thin = fit.known && fit.memory_effects.is_empty() && self.denominator < THIN_FIT_MASS;
        if fit.known {
            fit.score = fit_score(self.numerator, self.denominator);
            fit.unblocked_score = fit_score(
                self.numerator - self.avoided * AVOID_VALUE,
                self.denominator - self.avoided,
            );
        }
        fit
    }

    /// Names the history-scored traits that moved the fit most.
    fn explain_observed(&mut self, fit: &mut FitScore) {
        self.observed
            .sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, name, memories) in self.observed.iter().filter(|o| o.0 > 0.0) {
            if fit.liked_traits.len() < EXPLAINED_TRAITS {
                fit.liked_traits.push(name.clone());
                fit.memory_ids.extend(memories.iter().cloned());
            }
        }
        for (_, name, memories) in self.observed.iter().rev().filter(|o| o.0 < 0.0) {
            if fit.disliked_traits.len() < EXPLAINED_TRAITS {
                fit.disliked_traits.push(name.clone());
                fit.memory_ids.extend(memories.iter().cloned());
            }
        }
    }
}

/// Maps the weighted sums of a candidate onto the 0..=100 fit scale.
fn fit_score(numerator: f64, denominator: f64) -> u8 {
    let mean = numerator / denominator.max(MIN_FIT_MASS);
    text::score(50.0 + 50.0 * (FIT_GAIN * mean).tanh())
}

/// A block that concerns the app itself rather than its traits.
fn app_block(app: &StoreApp, model: &TasteModel) -> Option<Block> {
    let (verdict, memory_id) = model.feedback(app.app_id)?;
    let reason = match verdict {
        GameVerdict::NotInterested => "You said you are not interested in this game.",
        GameVerdict::Disliked => "You said you disliked this game.",
        GameVerdict::Loved | GameVerdict::Liked | GameVerdict::Mixed => return None,
    };
    Some(Block {
        memory_id: memory_id.clone(),
        reason: reason.to_owned(),
    })
}

/// Splits active memories into taste rules (in winning order) and game
/// feedback.
fn compile_memories(
    memories: &[Memory],
    now: UnixSeconds,
) -> (Vec<TasteRule>, BTreeMap<AppId, Feedback>) {
    let mut rules = Vec::new();
    let mut feedback = BTreeMap::new();
    let mut active: Vec<&Memory> = memories.iter().filter(|m| m.is_active(now)).collect();
    // The memory in force last, so it replaces the others on its subject.
    active.sort_by(|a, b| a.precedence().cmp(&b.precedence()));
    for memory in active {
        match &memory.rule {
            Some(Rule::Taste { subject, sentiment }) => {
                let matcher = SubjectMatcher::new(subject);
                if !matcher.canonical().is_empty() {
                    rules.push(TasteRule {
                        matcher,
                        subject: subject.trim().to_owned(),
                        sentiment: *sentiment,
                        memory_id: memory.id.clone(),
                        updated_at: memory.updated_at,
                    });
                }
            }
            Some(Rule::GameFeedback {
                app_id, verdict, ..
            }) => {
                let compiled = Feedback {
                    verdict: *verdict,
                    memory_id: memory.id.clone(),
                };
                feedback.insert(*app_id, compiled);
            }
            _ => {}
        }
    }
    // Several live memories may name the same subject (a temporary one
    // shadowing a lasting one): only the one in force counts. `rules` is
    // in order of precedence here, so the last of each subject is kept.
    let mut latest: BTreeMap<String, TasteRule> = BTreeMap::new();
    for rule in rules {
        latest.insert(rule.matcher.canonical().to_owned(), rule);
    }
    let mut rules: Vec<TasteRule> = latest.into_values().collect();
    rules.sort_by(|a, b| {
        severity(b.sentiment)
            .cmp(&severity(a.sentiment))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.memory_id.cmp(&b.memory_id))
    });
    (rules, feedback)
}

/// Pairs owned games with their metadata and computes each one's
/// evidence. Games the user rated but does not own join with zero
/// playtime, so "I loved it on console" still counts.
fn collect_games(
    owned: &[OwnedGame],
    metadata: &BTreeMap<AppId, &StoreApp>,
    feedback: &BTreeMap<AppId, Feedback>,
    now: UnixSeconds,
) -> Vec<GameEvidence> {
    let mut games: BTreeMap<AppId, GameEvidence> = BTreeMap::new();
    let rated_elsewhere = feedback
        .keys()
        .filter_map(|id| metadata.get(id))
        .map(|app| {
            let unowned = OwnedGame {
                app_id: app.app_id,
                name: app.name.clone(),
                playtime_minutes: 0,
                playtime_2weeks_minutes: 0,
                last_played: None,
                playtime_deck_minutes: 0,
            };
            (unowned, false)
        });
    let all = owned
        .iter()
        .cloned()
        .map(|g| (g, true))
        .chain(rated_elsewhere);
    for (game, is_owned) in all {
        let Some(app) = metadata.get(&game.app_id) else {
            continue;
        };
        let is_game = app.kind == AppKind::Game;
        let verdict = feedback.get(&game.app_id).map(|f| f.verdict);
        let (evidence, boosted) = if is_game {
            game_evidence(&game, verdict, now)
        } else {
            (0.0, false)
        };
        games.entry(game.app_id).or_insert_with(|| GameEvidence {
            game,
            owned: is_owned,
            is_game,
            evidence,
            boosted,
            traits: extract(app),
            vector: TraitVector::default(),
        });
    }
    games.into_values().collect()
}

/// `e_g`: playtime evidence times recency, overridden by feedback. The
/// flag says whether feedback raised it above what playtime alone gave.
fn game_evidence(game: &OwnedGame, verdict: Option<GameVerdict>, now: UnixSeconds) -> (f64, bool) {
    let observed = playtime_evidence(game.playtime_minutes) * recency(game, now);
    let stated = match verdict {
        Some(GameVerdict::Loved) => LOVED_EVIDENCE,
        Some(GameVerdict::Liked) => LIKED_EVIDENCE,
        Some(GameVerdict::Mixed | GameVerdict::Disliked) => return (0.0, false),
        Some(GameVerdict::NotInterested) | None => return (observed, false),
    };
    (observed.max(stated), stated > observed)
}

/// Sums evidence into per-trait statistics.
fn accumulate(
    games: &[GameEvidence],
    feedback: &BTreeMap<AppId, Feedback>,
) -> BTreeMap<String, TraitStat> {
    let mut traits: BTreeMap<String, TraitStat> = BTreeMap::new();
    for game in games.iter().filter(|g| g.evidence > 0.0) {
        let booster = feedback
            .get(&game.game.app_id)
            .filter(|_| game.boosted)
            .map(|f| f.memory_id.clone());
        for source in game.traits.iter().filter(|t| t.weight > 0.0) {
            let stat = traits
                .entry(source.key.clone())
                .or_insert_with(|| TraitStat::new(source));
            stat.weighted += game.evidence * source.weight * source.weight;
            stat.evidence += game.evidence;
            stat.games += 1;
            stat.minutes += u64::from(game.game.playtime_minutes);
            stat.examples
                .push((game.game.playtime_minutes, game.game.name.clone()));
            stat.boosted_by.extend(booster.iter().cloned());
        }
    }
    traits
}

/// Subtracts the penalties of disliked games from their distinctive tags.
fn apply_dislikes(
    traits: &mut BTreeMap<String, TraitStat>,
    games: &[GameEvidence],
    feedback: &BTreeMap<AppId, Feedback>,
) {
    for game in games.iter().filter(|g| g.is_game) {
        let Some(disliked) = feedback
            .get(&game.game.app_id)
            .filter(|f| f.verdict == GameVerdict::Disliked)
        else {
            continue;
        };
        let tags = game
            .traits
            .iter()
            .filter(|t| t.kind == TraitKind::Tag && t.weight > 0.0);
        for tag in tags {
            let stat = traits
                .entry(tag.key.clone())
                .or_insert_with(|| TraitStat::new(tag));
            let unprotected = (1.0 - stat.evidence / PROTECTING_EVIDENCE).max(0.0);
            let penalty = DISLIKED_GAME_PENALTY * tag.weight * stat.info * unprotected;
            if penalty > 0.0 {
                stat.penalty += penalty;
                stat.penalty_memory
                    .get_or_insert_with(|| disliked.memory_id.clone());
            }
        }
    }
}

fn history_affinity(stat: &TraitStat) -> TraitAffinity {
    TraitAffinity {
        name: stat.name.clone(),
        kind: stat.kind,
        score: round2(stat.affinity()),
        hours: (stat.minutes as f64 / 6.0).round() / 10.0,
        games: stat.games,
        examples: stat.examples.iter().map(|(_, name)| name.clone()).collect(),
        memory_id: stat.penalty_memory.clone().filter(|_| stat.strength < 0.0),
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Sorts by score (descending for likes, ascending for dislikes), then name.
fn sort_affinities(entries: &mut [TraitAffinity], descending: bool) {
    entries.sort_by(|a, b| {
        let by_score = if descending {
            b.score.total_cmp(&a.score)
        } else {
            a.score.total_cmp(&b.score)
        };
        by_score.then_with(|| a.name.cmp(&b.name))
    });
}

/// Share of a profile each secondary vocabulary may take. Tags are the
/// primary vocabulary; without caps, a library of forty RPGs would list
/// the genre "RPG", the feature "Single-player" and three studios before
/// any of the tags that actually describe the taste.
fn kind_cap(kind: TraitKind, limit: usize) -> usize {
    match kind {
        TraitKind::Tag => limit,
        TraitKind::Genre | TraitKind::Developer => limit.div_ceil(5),
        TraitKind::Feature => limit.div_ceil(8),
    }
}

/// Keeps the first `remembered` entries (memories) and fills up to
/// `limit` from the rest, which must be sorted, respecting [`kind_cap`].
fn cap_by_kind(entries: Vec<TraitAffinity>, remembered: usize, limit: usize) -> Vec<TraitAffinity> {
    let mut used: BTreeMap<u8, usize> = BTreeMap::new();
    let mut kept = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        if index < remembered {
            kept.push(entry);
            continue;
        }
        let count = used.entry(entry.kind as u8).or_default();
        if kept.len() < limit.max(remembered) && *count < kind_cap(entry.kind, limit) {
            *count += 1;
            kept.push(entry);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::library;
    use crate::memory::MemorySource;
    use crate::testing::{owned, store_app};

    const NOW: UnixSeconds = 1_800_000_000;
    const YEAR: i64 = 365 * text::DAY;

    fn played(id: u32, name: &str, hours: u32, years_ago: i64) -> OwnedGame {
        OwnedGame {
            last_played: Some(NOW - years_ago * YEAR),
            ..owned(id, name, hours * 60)
        }
    }

    fn memory(id: &str, rule: Rule) -> Memory {
        Memory {
            id: MemoryId(id.to_owned()),
            text: "user statement".to_owned(),
            rule: Some(rule),
            source: MemorySource::Conversation,
            created_at: NOW - 100,
            updated_at: NOW - 100,
            expires_at: None,
        }
    }

    fn taste(id: &str, subject: &str, sentiment: Sentiment) -> Memory {
        memory(
            id,
            Rule::Taste {
                subject: subject.to_owned(),
                sentiment,
            },
        )
    }

    fn feedback(id: &str, app: u32, verdict: GameVerdict) -> Memory {
        memory(
            id,
            Rule::GameFeedback {
                app_id: AppId(app),
                name: "game".to_owned(),
                verdict,
            },
        )
    }

    const SOULS: &[&str] = &[
        "Souls-like",
        "Dark Fantasy",
        "Action RPG",
        "Difficult",
        "Singleplayer",
    ];
    const FARM: &[&str] = &[
        "Farming Sim",
        "Life Sim",
        "Relaxing",
        "Pixel Graphics",
        "Singleplayer",
    ];

    /// Four Souls-likes played recently for 75 hours each.
    fn souls_fan() -> (Vec<OwnedGame>, Vec<StoreApp>) {
        let names = ["Ash", "Bone", "Cinder", "Dusk"];
        let games = (1..=4)
            .map(|i| played(i, names[i as usize - 1], 75, 0))
            .collect();
        let apps = (1..=4)
            .map(|i| store_app(i, names[i as usize - 1], SOULS))
            .collect();
        (games, apps)
    }

    fn strength(model: &TasteModel, key: &str) -> f64 {
        model.traits.get(key).map_or(0.0, |s| s.strength)
    }

    #[test]
    fn playtime_spans_a_wide_scale_and_is_bounded() {
        assert_eq!(playtime_evidence(0), 0.0);
        assert_eq!(playtime_evidence(119), 0.0, "under two hours is backlog");
        let two_hours = playtime_evidence(120);
        assert!(two_hours > 0.0 && two_hours < 0.1, "{two_hours}");
        assert!((playtime_evidence(100 * 60) - 1.0).abs() < 1e-9);
        // Hundreds of hours dominate a dozen: 400 h count more than ten
        // times as much as 12 h, and 4,000 h about twice as much again.
        let dozen = playtime_evidence(12 * 60);
        let hundreds = playtime_evidence(400 * 60);
        let thousands = playtime_evidence(4_000 * 60);
        assert!(hundreds > 10.0 * dozen, "{hundreds} {dozen}");
        assert!(thousands > 1.8 * hundreds && thousands < 2.2 * hundreds);
        assert_eq!(playtime_evidence(u32::MAX), MAX_PLAYTIME_EVIDENCE);
        // Monotonic, without a jump where the curve changes at 100 hours.
        let mut previous = 0.0;
        for minutes in (0..=600 * 60).step_by(30) {
            let evidence = playtime_evidence(minutes);
            assert!(evidence >= previous, "{minutes}");
            assert!(evidence - previous < 0.1, "{minutes}");
            previous = evidence;
        }
    }

    #[test]
    fn recency_decays_smoothly_and_unknown_is_neutral() {
        let last_month = recency(&played(1, "a", 10, 0), NOW);
        let six_years = recency(&played(1, "a", 10, 6), NOW);
        let unknown = recency(&owned(1, "a", 600), NOW);
        assert!(last_month > 0.99);
        assert!(six_years > RECENCY_FLOOR && six_years < 0.45, "{six_years}");
        assert_eq!(unknown, NEUTRAL_RECENCY);
        assert!(six_years < unknown && unknown < last_month);
        // A last-played time in the future (clock skew) is "now", not a panic.
        let future = OwnedGame {
            last_played: Some(NOW + YEAR),
            ..owned(1, "a", 600)
        };
        assert_eq!(recency(&future, NOW), 1.0);
    }

    #[test]
    fn catalogue_share_keys_are_canonical_and_shares_are_sane() {
        for (index, (key, share)) in CATALOGUE_SHARE.iter().enumerate() {
            assert_eq!(&crate::traits::canonical(key), key);
            assert!(*share > RARE_SHARE && *share < 1.0, "{key}");
            assert!(
                CATALOGUE_SHARE[..index]
                    .iter()
                    .all(|(other, _)| other != key),
                "{key} is listed twice"
            );
        }
    }

    #[test]
    fn informativeness_follows_catalogue_rarity() {
        // As the store spells them, through the same canonical form.
        let info = |name: &str| informativeness(&crate::traits::canonical(name));
        assert_eq!(info("Grand Strategy"), 1.0);
        assert_eq!(info("Some Studio"), 1.0);
        assert!(info("Indie") < 0.15 && info("Singleplayer") < 0.2);
        assert!(info("Single-player") < 0.2, "the store feature too");
        assert!(info("Action") < 0.3 && info("Casual") < 0.3);
        assert!(info("Strategy") >= SPECIFIC_INFO && info("Strategy") < 0.5);
        assert!(info("Pixel Graphics") > 0.5 && info("Pixel Graphics") < 0.7);
        assert!(info("Difficult") > 0.75);
        assert!(info("Indie") < info("Action") && info("Action") < info("RPG"));
        assert!(info("RPG") < info("Horror") && info("Horror") < info("Souls-like"));
    }

    #[test]
    fn generic_tags_neither_carry_nor_dilute_a_fit() {
        const GENERIC: &[&str] = &["Action", "Indie", "Adventure", "Singleplayer", "Casual"];
        // A souls fan whose games also carry the usual generic tags.
        let tags: Vec<&str> = SOULS.iter().chain(GENERIC).copied().collect();
        let (games, mut apps) = souls_fan();
        for app in &mut apps {
            app.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        }
        let model = TasteModel::build(&games, &apps, &[], NOW);
        // Shovelware that shares every generic tag and nothing else.
        let shovelware = model.score(&store_app(60, "Asset Flip", GENERIC));
        assert!(shovelware.known && shovelware.thin);
        assert!(
            (48..=56).contains(&shovelware.score),
            "{}",
            shovelware.score
        );
        assert!(shovelware.liked_traits.is_empty(), "nothing to point to");
        // A true genre match, with or without the generic tail.
        let bare = model.score(&store_app(61, "Ember", &SOULS[..4]));
        let tailed = model.score(&store_app(62, "Ember II", &tags));
        assert!(!bare.thin && !tailed.thin);
        assert!(
            bare.score >= 90 && tailed.score >= 90,
            "{} {}",
            bare.score,
            tailed.score
        );
        assert!(
            bare.score.abs_diff(tailed.score) <= 3,
            "the tail dilutes nothing"
        );
        assert!(bare.score >= shovelware.score + 35);
        // A specific genre the user has no history with, with the same
        // generic tail, is not lifted by the tail either.
        let other: Vec<&str> = ["Tower Defense", "Hidden Object"]
            .iter()
            .chain(GENERIC)
            .copied()
            .collect();
        let unrelated = model.score(&store_app(63, "Filler", &other));
        // Just under the midpoint: with four played games, never having
        // played a genre says little, but not nothing.
        assert!((44..=50).contains(&unrelated.score), "{}", unrelated.score);
        assert!(
            !unrelated
                .liked_traits
                .iter()
                .any(|t| GENERIC.contains(&t.as_str()))
        );
    }

    #[test]
    fn a_candidate_needs_evidence_on_several_informative_traits() {
        let (games, apps) = souls_fan();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let one_tag = model.score(&store_app(60, "Coincidence", &["Souls-like"]));
        let full = model.score(&store_app(61, "Ember", SOULS));
        assert!(one_tag.thin, "one shared tag is thin evidence");
        assert!(one_tag.score < 80 && one_tag.score + 10 <= full.score);
        assert!(!full.thin);
    }

    #[test]
    fn strength_follows_where_the_hours_went() {
        // 600 hours of grand strategy, a dozen hours each of two others.
        let games = vec![
            played(1, "Empire", 400, 0),
            played(2, "Crown", 200, 0),
            played(3, "Sprint", 12, 0),
            played(4, "Maze", 12, 0),
        ];
        let apps = vec![
            store_app(1, "Empire", &["Grand Strategy", "Historical"]),
            store_app(2, "Crown", &["Grand Strategy", "Medieval"]),
            store_app(3, "Sprint", &["Racing", "Arcade"]),
            store_app(4, "Maze", &["Tower Defense", "Casual"]),
        ];
        let model = TasteModel::build(&games, &apps, &[], NOW);
        assert!(strength(&model, "grandstrategy") > 0.9);
        assert!(strength(&model, "racing") < 0.15);
        assert!(strength(&model, "towerdefense") < 0.15);
        let profile = model.profile(library::stats(&games), true, 10);
        assert_eq!(profile.likes[0].name, "Grand Strategy");
        assert!(profile.likes[0].score > 0.9);
        let racing = profile.likes.iter().find(|l| l.name == "Racing");
        assert!(racing.is_none_or(|l| l.score < 0.15), "{racing:?}");
        // A new grand strategy game is a strong match; a tower defense
        // game the user tried for an evening is not.
        let strategy = model.score(&store_app(
            60,
            "Throne",
            &["Grand Strategy", "Medieval", "Historical"],
        ));
        let filler = model.score(&store_app(
            61,
            "Lanes",
            &["Tower Defense", "Casual", "Strategy"],
        ));
        assert!(strategy.score >= 85, "{}", strategy.score);
        assert!(filler.score <= 60, "{}", filler.score);
    }

    #[test]
    fn a_game_is_never_evidence_for_itself() {
        let (mut games, mut apps) = souls_fan();
        games.push(played(9, "Acre", 300, 0));
        apps.push(store_app(9, "Acre", FARM));
        let with = TasteModel::build(&games, &apps, &[], NOW);
        let without = TasteModel::build(&games[..4], &apps[..4], &[], NOW);
        // 300 hours in the one farming game do not make it fit itself.
        let own = with.score(&apps[4]);
        assert_eq!(own.score, without.score(&apps[4]).score);
        assert!(own.score <= 55, "{}", own.score);
        assert!(own.liked_traits.is_empty());
        // The same holds for one of several: scoring Ash uses the other
        // three souls-likes only.
        let three = TasteModel::build(&games[1..4], &apps[1..4], &[], NOW);
        assert_eq!(without.score(&apps[0]).score, three.score(&apps[0]).score);
        // A game played for under two hours is backlog, not evidence.
        let mut barely = games[..4].to_vec();
        barely.push(owned(20, "Tried", 110));
        let mut barely_apps = apps[..4].to_vec();
        barely_apps.push(store_app(20, "Tried", FARM));
        let model = TasteModel::build(&barely, &barely_apps, &[], NOW);
        assert_eq!(model.evidence_games(), 4);
        assert_eq!(strength(&model, "farmingsim"), 0.0);
        assert_eq!(
            model.score(&barely_apps[4]).score,
            without.score(&barely_apps[4]).score
        );
    }

    #[test]
    fn earlier_tags_carry_more_strength() {
        let (games, apps) = souls_fan();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        assert!(strength(&model, "soulslike") > strength(&model, "actionrpg"));
        assert!(strength(&model, "actionrpg") > strength(&model, "difficult"));
        assert!(strength(&model, "soulslike") > 0.6);
    }

    #[test]
    fn breadth_beats_a_single_outlier() {
        // 800 hours in one game against the same 800 hours over eight
        // games, in one library. Strength is relative to the strongest
        // trait, so the comparison is made inside one model.
        let mut games = vec![played(1, "One", 800, 0)];
        let mut apps = vec![store_app(1, "One", &["Roguelike"])];
        for id in 2..=9 {
            games.push(played(id, "Many", 100, 0));
            apps.push(store_app(id, "Many", &["Tactics"]));
        }
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let (broad, single) = (&model.traits["tactic"], &model.traits["roguelike"]);
        assert!(broad.weighted > 2.0 * single.weighted);
        assert!(broad.strength > single.strength + 0.2);
    }

    #[test]
    fn recent_play_outweighs_old_play() {
        let games = vec![played(1, "Old", 100, 6), played(2, "New", 100, 0)];
        let apps = vec![
            store_app(1, "Old", &["Racing"]),
            store_app(2, "New", &["Puzzle"]),
        ];
        let model = TasteModel::build(&games, &apps, &[], NOW);
        assert!(strength(&model, "puzzle") > strength(&model, "racing") * 1.5);
    }

    #[test]
    fn traits_on_most_of_the_catalogue_are_damped() {
        // Twenty games all tagged Singleplayer; five of them are Roguelikes.
        let games: Vec<OwnedGame> = (1..=20).map(|i| played(i, "g", 40, 0)).collect();
        let apps: Vec<StoreApp> = (1..=20)
            .map(|i| {
                let unique = format!("Unique{i}");
                let tags: Vec<&str> = if i <= 5 {
                    vec!["Singleplayer", "Roguelike", &unique]
                } else {
                    vec!["Singleplayer", &unique]
                };
                store_app(i, "g", &tags)
            })
            .collect();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let single = &model.traits["singleplayer"];
        let rogue = &model.traits["roguelike"];
        assert!(single.info < 0.45, "{}", single.info);
        assert!(rogue.info > 0.9, "{}", rogue.info);
        // Although Singleplayer is the top tag of four times as many games,
        // the candidate that only shares it fits worse than the Roguelike.
        let generic = model.score(&store_app(90, "Generic", &["Singleplayer", "Trains"]));
        let specific = model.score(&store_app(91, "Specific", &["Roguelike", "Trains"]));
        assert!(specific.score > generic.score);
    }

    #[test]
    fn four_shared_tags_are_not_mistaken_for_generic() {
        let (games, apps) = souls_fan();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        assert!(model.traits["soulslike"].info > 0.9);
        assert!(model.traits["singleplayer"].info < 0.6);
    }

    #[test]
    fn matching_candidates_score_high_and_unrelated_ones_neutral() {
        let (games, apps) = souls_fan();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        assert!(model.is_usable());
        let souls = model.score(&store_app(50, "Ember", SOULS));
        let farm = model.score(&store_app(51, "Acre", FARM));
        assert!(souls.score >= 80, "{}", souls.score);
        assert!((45..=60).contains(&farm.score), "{}", farm.score);
        assert_eq!(souls.liked_traits[0], "Souls-like");
        assert!(souls.blocked.is_none() && souls.memory_ids.is_empty());
    }

    #[test]
    fn missing_metadata_is_unknown_not_negative() {
        let (games, apps) = souls_fan();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let bare = model.score(&store_app(60, "Bare", &[]));
        assert_eq!(bare.score, 50);
        assert!(!bare.known);
        assert!(bare.liked_traits.is_empty() && bare.disliked_traits.is_empty());
        // Owned games without metadata are skipped, not counted against anything.
        let partial = TasteModel::build(&games, &apps[..3], &[], NOW);
        assert_eq!(partial.evidence_games(), 3);
        assert_eq!(partial.coverage(false).games_with_metadata, 3);
        assert_eq!(partial.coverage(false).hours_covered, 0.75);
    }

    #[test]
    fn tiny_and_idle_libraries_are_not_usable() {
        let empty = TasteModel::build(&[], &[], &[], NOW);
        assert!(!empty.is_usable());
        assert_eq!(empty.score(&store_app(1, "x", SOULS)).score, 50);

        // One game played for fifty hours is too thin to judge by.
        let (games, apps) = souls_fan();
        let mut one = games[..1].to_vec();
        one[0].playtime_minutes = 50 * 60;
        let thin = TasteModel::build(&one, &apps, &[], NOW);
        assert!(!thin.is_usable() && !thin.is_narrow());

        // Two well-played games are a usable but narrow profile. (They
        // used to count as unusable; a profile that rests on real play is
        // now used and described as narrow instead of being discarded.)
        let two = TasteModel::build(&games[..2], &apps, &[], NOW);
        assert!(two.is_usable() && two.is_narrow());
        assert!(!TasteModel::build(&games, &apps, &[], NOW).is_narrow());

        // Thousands of hours in a single game: usable, and narrow.
        let mut addict = games[..1].to_vec();
        addict[0].playtime_minutes = 4_000 * 60;
        let model = TasteModel::build(&addict, &apps, &[], NOW);
        assert!(model.is_usable() && model.is_narrow());

        // Twenty games idled for twenty minutes each are no evidence.
        let idle: Vec<OwnedGame> = (1..=20).map(|i| owned(i, "idle", 20)).collect();
        let idle_apps: Vec<StoreApp> = (1..=20).map(|i| store_app(i, "idle", SOULS)).collect();
        let model = TasteModel::build(&idle, &idle_apps, &[], NOW);
        assert_eq!(model.evidence_games(), 0);
        assert!(!model.is_usable());
    }

    #[test]
    fn non_games_are_not_taste_evidence() {
        let (mut games, mut apps) = souls_fan();
        games.push(played(9, "Wallpaper Tool", 3_000, 0));
        let mut tool = store_app(9, "Wallpaper Tool", &["Utilities", "Software"]);
        tool.kind = AppKind::Software;
        apps.push(tool);
        let model = TasteModel::build(&games, &apps, &[], NOW);
        assert_eq!(model.evidence_games(), 4);
        assert!(!model.traits.contains_key("utilitie"));
    }

    #[test]
    fn love_and_like_raise_a_trait_without_history() {
        let (games, apps) = souls_fan();
        let candidate = store_app(70, "Loop", &["Roguelike", "Card Game", "Strategy"]);
        let before = TasteModel::build(&games, &apps, &[], NOW).score(&candidate);
        let liked = TasteModel::build(
            &games,
            &apps,
            &[taste("m1", "roguelikes", Sentiment::Like)],
            NOW,
        )
        .score(&candidate);
        let loved = TasteModel::build(
            &games,
            &apps,
            &[taste("m1", "roguelikes", Sentiment::Love)],
            NOW,
        )
        .score(&candidate);
        assert!(
            liked.score > before.score + 8,
            "{} {}",
            liked.score,
            before.score
        );
        assert!(loved.score > liked.score);
        assert_eq!(loved.liked_traits, ["Roguelike"]);
        assert_eq!(loved.memory_ids, [MemoryId("m1".into())]);
        assert_eq!(loved.memory_effects[0].trait_name, "Roguelike");
        assert_eq!(loved.memory_effects[0].sentiment, Sentiment::Love);
    }

    #[test]
    fn dislike_lowers_but_does_not_block() {
        let (games, apps) = souls_fan();
        let candidate = store_app(50, "Ember", SOULS);
        let memories = [taste("m1", "difficult", Sentiment::Dislike)];
        let plain = TasteModel::build(&games, &apps, &[], NOW).score(&candidate);
        let disliked = TasteModel::build(&games, &apps, &memories, NOW).score(&candidate);
        assert!(disliked.score < plain.score - 10);
        assert!(disliked.score > 50, "everything else still fits");
        assert!(disliked.blocked.is_none());
        assert_eq!(disliked.disliked_traits, ["Difficult"]);
    }

    #[test]
    fn avoid_is_a_hard_block_even_on_a_favourite_trait() {
        let (games, apps) = souls_fan();
        let memories = [taste("m9", "souls like", Sentiment::Avoid)];
        let model = TasteModel::build(&games, &apps, &memories, NOW);
        let fit = model.score(&store_app(50, "Ember", SOULS));
        let block = fit.blocked.expect("blocked");
        assert_eq!(block.memory_id, MemoryId("m9".into()));
        assert!(block.reason.contains("Souls-like"));
        assert!(fit.score < 50);
        assert!(
            fit.unblocked_score > 70,
            "the withheld match is still measurable"
        );
        assert!(model.score(&store_app(51, "Acre", FARM)).blocked.is_none());
    }

    #[test]
    fn memories_match_features_developers_and_publishers() {
        let mut app = store_app(80, "Squad", &["Shooter"]);
        app.features = vec!["Online Co-op".into(), "In-App Purchases".into()];
        app.developers = vec!["Tiny Studio".into()];
        app.publishers = vec!["Mega Corp".into()];
        let score = |memories: &[Memory]| TasteModel::build(&[], &[], memories, NOW).score(&app);
        assert!(score(&[taste("m", "coop", Sentiment::Love)]).score > 60);
        assert!(score(&[taste("m", "tiny studio", Sentiment::Love)]).score > 60);
        assert!(
            score(&[taste("m", "Mega Corp", Sentiment::Avoid)])
                .blocked
                .is_some()
        );
        assert!(
            score(&[taste("m", "in-app purchases", Sentiment::Avoid)])
                .blocked
                .is_some()
        );
    }

    #[test]
    fn one_memory_counts_once_however_many_traits_it_matches() {
        let mut twice = store_app(80, "Squad", &["Co-op", "Shooter", "Loot"]);
        twice.features = vec!["Online Co-op".into(), "LAN Co-op".into()];
        let once = store_app(81, "Duo", &["Co-op", "Shooter", "Loot"]);
        let model = TasteModel::build(&[], &[], &[taste("m", "coop", Sentiment::Love)], NOW);
        let (a, b) = (model.score(&twice), model.score(&once));
        assert_eq!(a.score, b.score);
        assert_eq!(a.memory_effects.len(), 1);
        assert_eq!(a.memory_effects[0].trait_name, "Co-op");
    }

    #[test]
    fn a_narrower_nested_memory_replaces_the_broader_one() {
        let memories = [
            taste("broad", "horror", Sentiment::Avoid),
            taste("narrow", "survival horror", Sentiment::Love),
        ];
        let model = TasteModel::build(&[], &[], &memories, NOW);
        let narrow = model.score(&store_app(1, "Dread", &["Survival Horror", "Crafting"]));
        assert!(narrow.blocked.is_none());
        assert!(narrow.score > 60);
        assert_eq!(narrow.memory_ids, [MemoryId("narrow".into())]);
        // A survival horror game usually carries the plain "Horror" tag
        // too. The narrower statement is about exactly this kind of game,
        // so it decides. (Before, the broad avoid still blocked here,
        // which made "I avoid horror but love survival horror"
        // unusable for nearly every survival horror game.)
        let both = model.score(&store_app(
            2,
            "Fear",
            &["Horror", "Survival Horror", "Gore"],
        ));
        assert!(both.blocked.is_none());
        assert_eq!(both.memory_ids, [MemoryId("narrow".into())]);
        assert_eq!(both.liked_traits, ["Survival Horror"]);
        assert!(both.disliked_traits.is_empty());
        // Any other horror game is still blocked.
        for tags in [
            &["Horror", "Crafting"][..],
            &["Psychological Horror", "Survival"],
        ] {
            let fit = model.score(&store_app(3, "Dark", tags));
            assert_eq!(
                fit.blocked.map(|b| b.memory_id),
                Some(MemoryId("broad".into())),
                "{tags:?}"
            );
        }
        // The other way round: a narrower avoid inside a broader love.
        let memories = [
            taste("broad", "horror", Sentiment::Love),
            taste("narrow", "survival horror", Sentiment::Avoid),
        ];
        let model = TasteModel::build(&[], &[], &memories, NOW);
        let fit = model.score(&store_app(2, "Fear", &["Horror", "Survival Horror"]));
        assert_eq!(
            fit.blocked.map(|b| b.memory_id),
            Some(MemoryId("narrow".into()))
        );
        let plain = model.score(&store_app(3, "Dark", &["Horror", "Gore"]));
        assert!(plain.blocked.is_none() && plain.score > 60);
    }

    #[test]
    fn an_avoid_is_never_bypassed_by_an_unrelated_longer_subject() {
        // "online" and "co-op" both match "Online Co-op"; neither is
        // nested in the other, so the avoid stands whatever its length.
        for (liked, sentiment) in [
            ("online", Sentiment::Like),
            ("online", Sentiment::Love),
            ("multiplayer online", Sentiment::Love),
        ] {
            let memories = [
                taste("avoid", "co-op", Sentiment::Avoid),
                taste("like", liked, sentiment),
            ];
            let model = TasteModel::build(&[], &[], &memories, NOW);
            let mut app = store_app(1, "Squad", &["Shooter", "Multiplayer Online Co-op"]);
            app.features = vec!["Online Co-op".into()];
            let fit = model.score(&app);
            assert_eq!(
                fit.blocked.map(|b| b.memory_id),
                Some(MemoryId("avoid".into())),
                "{liked}"
            );
            assert!(fit.score < 50, "{liked}: {}", fit.score);
        }
        // A long avoided subject against a short loved one, same trait.
        let memories = [
            taste("avoid", "horror", Sentiment::Avoid),
            taste("love", "survival", Sentiment::Love),
        ];
        let model = TasteModel::build(&[], &[], &memories, NOW);
        let fit = model.score(&store_app(1, "Dread", &["Survival Horror"]));
        assert_eq!(
            fit.blocked.map(|b| b.memory_id),
            Some(MemoryId("avoid".into()))
        );
    }

    #[test]
    fn a_dislike_is_not_turned_into_a_reason_by_an_unrelated_like() {
        let memories = [
            taste("dislike", "co-op", Sentiment::Dislike),
            taste("like", "online", Sentiment::Love),
        ];
        let model = TasteModel::build(&[], &[], &memories, NOW);
        let fit = model.score(&store_app(1, "Squad", &["Online Co-op", "Shooter"]));
        assert_eq!(fit.disliked_traits, ["Online Co-op"]);
        assert!(fit.liked_traits.is_empty());
        assert!(fit.score < 50, "{}", fit.score);
        assert_eq!(fit.memory_effects.len(), 1);
        assert_eq!(fit.memory_effects[0].sentiment, Sentiment::Dislike);
        // On a game where only the liked subject matches, it counts.
        let online = model.score(&store_app(2, "Arena", &["Online PvP", "Shooter"]));
        assert_eq!(online.liked_traits, ["Online PvP"]);
    }

    #[test]
    fn of_several_live_memories_on_one_subject_the_newest_counts() {
        let (games, apps) = souls_fan();
        let ember = store_app(50, "Ember", SOULS);
        let lasting = taste("lasting", "Souls-like", Sentiment::Love);
        let mut temporary = taste("temporary", "souls like", Sentiment::Avoid);
        temporary.created_at = NOW - 50;
        temporary.updated_at = NOW - 50;
        temporary.expires_at = Some(NOW + 1_000);
        let memories = [lasting.clone(), temporary.clone()];
        // While the temporary memory lives, it shadows the lasting one.
        let model = TasteModel::build(&games, &apps, &memories, NOW);
        let fit = model.score(&ember);
        assert_eq!(
            fit.blocked.as_ref().map(|b| &b.memory_id),
            Some(&MemoryId("temporary".into()))
        );
        assert_eq!(fit.memory_ids, [MemoryId("temporary".into())]);
        assert_eq!(
            model
                .profile(library::stats(&games), true, 10)
                .memories_applied,
            [MemoryId("temporary".into())]
        );
        // Editing the lasting one does not end that: it is still shadowed.
        let mut edited = lasting.clone();
        edited.updated_at = NOW - 10;
        let model = TasteModel::build(&games, &apps, &[edited, temporary.clone()], NOW);
        assert_eq!(
            model.score(&ember).memory_ids,
            [MemoryId("temporary".into())]
        );
        // Once it has expired, the lasting one applies again.
        let later = TasteModel::build(&games, &apps, &memories, NOW + 1_000);
        let fit = later.score(&ember);
        assert!(fit.blocked.is_none());
        assert_eq!(fit.memory_ids, [MemoryId("lasting".into())]);
        // Feedback on one game: the newest verdict counts too.
        let mut old = feedback("old", 50, GameVerdict::NotInterested);
        old.updated_at = NOW - 500;
        let new = feedback("new", 50, GameVerdict::Liked);
        let model = TasteModel::build(&games, &apps, &[new, old], NOW);
        assert!(model.score(&ember).blocked.is_none());
        assert_eq!(
            model.feedback(AppId(50)).unwrap().1,
            &MemoryId("new".into())
        );
    }

    #[test]
    fn expired_memories_are_ignored() {
        let mut expired = taste("m1", "souls-like", Sentiment::Avoid);
        expired.expires_at = Some(NOW - 1);
        let (games, apps) = souls_fan();
        let model = TasteModel::build(&games, &apps, &[expired], NOW);
        assert!(
            model
                .score(&store_app(50, "Ember", SOULS))
                .blocked
                .is_none()
        );
    }

    #[test]
    fn a_loved_short_game_counts_as_strong_evidence() {
        let (mut games, mut apps) = souls_fan();
        games.push(played(9, "Brief", 3, 0));
        apps.push(store_app(9, "Brief", &["Walking Simulator", "Narrative"]));
        let plain = TasteModel::build(&games, &apps, &[], NOW);
        let memories = [feedback("m5", 9, GameVerdict::Loved)];
        let loved = TasteModel::build(&games, &apps, &memories, NOW);
        assert!(strength(&loved, "walkingsimulator") > strength(&plain, "walkingsimulator") * 2.0);
        let candidate = store_app(60, "Stroll", &["Walking Simulator", "Narrative"]);
        let fit = loved.score(&candidate);
        assert!(fit.score > plain.score(&candidate).score + 10);
        assert_eq!(fit.memory_ids, [MemoryId("m5".into())]);
    }

    #[test]
    fn a_loved_game_counts_even_when_not_owned_or_barely_launched() {
        let apps = [store_app(9, "Console Classic", &["JRPG", "Turn-Based"])];
        let memories = [feedback("m5", 9, GameVerdict::Loved)];
        let model = TasteModel::build(&[owned(9, "Console Classic", 5)], &apps, &memories, NOW);
        assert_eq!(model.evidence_games(), 1);
        let unowned = TasteModel::build(&[], &apps, &memories, NOW);
        assert!(strength(&unowned, "jrpg") > 0.3);
    }

    #[test]
    fn a_disliked_game_penalises_only_its_distinctive_tags() {
        let games = vec![played(1, "Favourite", 200, 0), played(2, "Letdown", 6, 0)];
        let apps = vec![
            store_app(1, "Favourite", &["Open World", "RPG", "Fantasy"]),
            store_app(2, "Letdown", &["Open World", "RPG", "Survival Crafting"]),
        ];
        let plain = TasteModel::build(&games, &apps, &[], NOW);
        let memories = [feedback("m7", 2, GameVerdict::Disliked)];
        let model = TasteModel::build(&games, &apps, &memories, NOW);
        // Shared with the favourite: only the letdown's own (small)
        // positive evidence is gone; no penalty is applied.
        assert!(strength(&model, "openworld") > 0.3);
        assert!(strength(&model, "rpg") > 0.25);
        assert_eq!(model.traits["openworld"].penalty, 0.0);
        assert!(strength(&plain, "openworld") - strength(&model, "openworld") < 0.1);
        // Distinctive to the disliked game: negative, with the memory attached.
        assert!(strength(&model, "survivalcrafting") < -0.2);
        let fit = model.score(&store_app(
            60,
            "Scrap",
            &["Survival Crafting", "Base Building"],
        ));
        assert!(fit.score < 50);
        assert_eq!(fit.disliked_traits, ["Survival Crafting"]);
        assert_eq!(fit.memory_ids, [MemoryId("m7".into())]);
        // The disliked game itself is never recommended.
        assert!(model.score(&apps[1]).blocked.is_some());
    }

    #[test]
    fn mixed_feedback_is_neutral_and_not_interested_only_blocks_the_app() {
        let (mut games, mut apps) = souls_fan();
        games.push(played(9, "Meh", 100, 0));
        apps.push(store_app(9, "Meh", &["Racing", "Arcade"]));
        let mixed = TasteModel::build(&games, &apps, &[feedback("m", 9, GameVerdict::Mixed)], NOW);
        assert_eq!(strength(&mixed, "racing"), 0.0);
        assert!(mixed.score(&apps[4]).blocked.is_none());

        let memories = [feedback("m", 9, GameVerdict::NotInterested)];
        let model = TasteModel::build(&games, &apps, &memories, NOW);
        assert!(strength(&model, "racing") > 0.3, "its traits are untouched");
        assert_eq!(
            model.score(&apps[4]).blocked.map(|b| b.memory_id),
            Some(MemoryId("m".into()))
        );
        assert!(
            model
                .score(&store_app(60, "Drift", &["Racing"]))
                .blocked
                .is_none()
        );
    }

    #[test]
    fn similar_played_prefers_close_and_well_played_games() {
        let (mut games, mut apps) = souls_fan();
        games[0].playtime_minutes = 300 * 60;
        games.push(played(9, "Acre", 50, 0));
        apps.push(store_app(9, "Acre", FARM));
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let similar = model.similar_played(&store_app(50, "Ember", SOULS), 2);
        assert_eq!(similar.len(), 2);
        assert_eq!(similar[0].name, "Ash");
        assert_eq!(similar[0].playtime_hours, 300.0);
        assert_eq!(similar[0].shared_traits[0], "Souls-like");
        // A candidate never lists itself.
        let own = model.similar_played(&apps[0], 5);
        assert!(own.iter().all(|s| s.app_id != AppId(1)));
        // Nothing in the library resembles a racing game.
        assert!(
            model
                .similar_played(&store_app(51, "Drift", &["Racing"]), 3)
                .is_empty()
        );
    }

    #[test]
    fn similar_backlog_lists_unplayed_owned_games() {
        let (mut games, mut apps) = souls_fan();
        games.push(owned(20, "Unplayed Souls", 0));
        games.push(owned(21, "Unplayed Farm", 30));
        apps.push(store_app(20, "Unplayed Souls", SOULS));
        apps.push(store_app(21, "Unplayed Farm", FARM));
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let backlog = model.similar_in_backlog(&store_app(50, "Ember", SOULS), 3);
        let names: Vec<&str> = backlog.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Unplayed Souls"]);
    }

    #[test]
    fn similarity_is_symmetric_and_bounded() {
        let model = TasteModel::build(&[], &[], &[], NOW);
        let a = model.vector(&store_app(1, "a", SOULS));
        let b = model.vector(&store_app(2, "b", FARM));
        let empty = model.vector(&store_app(3, "c", &[]));
        assert!((a.similarity(&a) - 1.0).abs() < 1e-9);
        assert_eq!(a.similarity(&b), b.similarity(&a));
        assert!(a.similarity(&b) < 0.1);
        assert_eq!(a.similarity(&empty), 0.0);
        assert_eq!(empty.similarity(&empty), 0.0);
        assert_eq!(a.shared(&b, 4), ["Singleplayer"]);
    }

    #[test]
    fn the_profile_lists_likes_dislikes_and_what_shaped_it() {
        let (mut games, mut apps) = souls_fan();
        games.push(played(9, "Letdown", 4, 0));
        apps.push(store_app(9, "Letdown", &["Visual Novel", "Dating Sim"]));
        let memories = [
            taste("m1", "co-op", Sentiment::Love),
            taste("m2", "horror", Sentiment::Avoid),
            taste("m3", "difficult", Sentiment::Dislike),
            feedback("m4", 9, GameVerdict::Disliked),
            feedback("m5", 777, GameVerdict::NotInterested),
        ];
        let model = TasteModel::build(&games, &apps, &memories, NOW);
        let profile = model.profile(library::stats(&games), true, 10);

        let like_names: Vec<&str> = profile.likes.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(like_names[0], "co-op", "a loved trait leads the list");
        assert_eq!(profile.likes[0].score, 1.0);
        assert_eq!(profile.likes[0].memory_id, Some(MemoryId("m1".into())));
        assert_eq!(like_names[1], "Souls-like");
        assert_eq!(profile.likes[1].games, 4);
        assert_eq!(profile.likes[1].hours, 300.0);
        assert_eq!(profile.likes[1].examples.len(), 3);
        assert!(
            !like_names.contains(&"Difficult"),
            "the memory overrides history"
        );

        let dislike = |name: &str| profile.dislikes.iter().find(|d| d.name == name).unwrap();
        assert_eq!(profile.dislikes[0].name, "horror");
        assert_eq!(profile.dislikes[0].score, -1.0);
        assert_eq!(dislike("Difficult").score, -0.6);
        assert_eq!(dislike("Difficult").games, 4);
        assert!(dislike("Visual Novel").score < -0.3);
        assert_eq!(
            dislike("Visual Novel").memory_id,
            Some(MemoryId("m4".into()))
        );

        assert_eq!(profile.defining_games.len(), 4);
        assert_eq!(profile.coverage.played_games, 5);
        assert!(profile.coverage.complete);
        let applied: Vec<&str> = profile
            .memories_applied
            .iter()
            .map(|m| m.0.as_str())
            .collect();
        assert_eq!(applied, ["m1", "m2", "m3", "m4"]);
        assert_eq!(profile.generated_at, NOW);
    }

    #[test]
    fn profile_caps_secondary_vocabularies() {
        let games: Vec<OwnedGame> = (1..=12).map(|i| played(i, "g", 50, 0)).collect();
        let apps: Vec<StoreApp> = (1..=12)
            .map(|i| {
                let mut app = store_app(i, "g", &["Tactics", "Turn-Based"]);
                app.genres = (0..6).map(|g| format!("Genre{g}")).collect();
                app
            })
            .collect();
        let model = TasteModel::build(&games, &apps, &[], NOW);
        let profile = model.profile(library::stats(&games), true, 10);
        let genres = profile
            .likes
            .iter()
            .filter(|l| l.kind == TraitKind::Genre)
            .count();
        assert_eq!(genres, 2);
        assert!(profile.likes.iter().any(|l| l.name == "Tactics"));
    }

    #[test]
    fn scores_stay_in_range_for_awkward_inputs() {
        let (games, apps) = souls_fan();
        let memories = [
            taste("a", "souls-like", Sentiment::Love),
            taste("b", "dark fantasy", Sentiment::Avoid),
            taste("c", "", Sentiment::Avoid),
            taste("d", "!!!", Sentiment::Love),
        ];
        let model = TasteModel::build(&games, &apps, &memories, NOW);
        let mut odd = store_app(
            1,
            "",
            &["", "  ", "Souls-like", "Souls-like", "Dark Fantasy"],
        );
        odd.genres = vec![String::new()];
        let fit = model.score(&odd);
        assert!(fit.score <= 100);
        assert!(model.score(&store_app(2, "x", &["???"])).score <= 100);
        let huge: Vec<String> = (0..500).map(|i| format!("Tag {i}")).collect();
        let tags: Vec<&str> = huge.iter().map(String::as_str).collect();
        assert_eq!(model.vector(&store_app(3, "many", &tags)).entries.len(), 20);
    }

    #[test]
    fn building_is_deterministic() {
        let (games, apps) = souls_fan();
        let memories = [taste("m1", "co-op", Sentiment::Love)];
        let candidate = store_app(50, "Ember", SOULS);
        let first = TasteModel::build(&games, &apps, &memories, NOW);
        let mut reversed_games = games.clone();
        reversed_games.reverse();
        let mut reversed_apps = apps.clone();
        reversed_apps.reverse();
        let second = TasteModel::build(&reversed_games, &reversed_apps, &memories, NOW);
        assert_eq!(first.score(&candidate), second.score(&candidate));
        assert_eq!(
            first.profile(library::stats(&games), true, 10).likes,
            second.profile(library::stats(&games), true, 10).likes
        );
    }
}
