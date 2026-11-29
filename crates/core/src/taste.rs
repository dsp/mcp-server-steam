//! The taste model: what a user is drawn to, inferred from play history
//! and corrected by what they told us.
//!
//! # The formula
//!
//! **Evidence per game.** Each played game `g` contributes
//! `e_g = playtime(g) × recency(g)`, where
//!
//! - `playtime = min(ln(1 + hours) / ln(101), 1.25)`, and 0 under 30
//!   minutes. Log scaling gives diminishing returns: 2 h is 0.24, 10 h is
//!   0.52, 100 h is 1.0, and nothing counts for more than 1.25.
//! - `recency = 0.35 + 0.65 × 0.5^(years since last played / 2)`, or the
//!   neutral 0.675 when the last launch is unknown.
//! - Game feedback overrides: `Loved` lifts `e_g` to at least 1.0, `Liked`
//!   to at least 0.6; `Mixed` and `Disliked` set it to 0.
//!
//! **Strength per trait.** A game carries each of its traits with a weight
//! `w` (tag rank and vocabulary, see [`crate::traits`]). Summing over
//! games, `S_t = Σ e_g × w_{g,t}` and `strength_t = S_t / (S_t + 1.5)`.
//! Because each game's evidence is log-scaled and capped, eight games
//! sharing a trait add up to far more than one game with the same hours.
//!
//! **Informativeness per trait.** With `n_t` of `N` evidence games having
//! the trait, `share_t = (n_t + 10 × prior_t) / (N + 10)` and
//! `info_t = 1 − 0.7 × share_t²`. Traits on most of the user's games
//! ("Singleplayer") say little about what sets their taste apart.
//!
//! **Dislikes.** A `Disliked` game subtracts
//! `0.5 × w × info_t × max(0, 1 − E_t / 0.5)` from the strength of each of
//! its tags, where `E_t = Σ e_g` over the *other* games with that tag.
//! Tags the user demonstrably enjoys elsewhere are therefore untouched.
//!
//! **Fit of a candidate.** Over the candidate's traits,
//! `m = Σ w × info × strength / (Σ w × info + 0.5)` and
//! `fit = 50 + 50 × tanh(1.8 × m)`. A taste memory that matches the
//! candidate replaces the matched traits by one term of weight 2 and
//! value +1 (love), +0.6 (like), −0.6 (dislike) or −1 (avoid, which also
//! hard-blocks). A candidate without usable traits scores a neutral 50
//! and is flagged as unknown.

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
/// Half an hour is a launch, a tutorial, or idling for trading cards. It
/// tells us neither that the user liked the game nor that they bounced
/// off it, so it counts for nothing in either direction.
pub const MIN_SIGNAL_MINUTES: u32 = 30;

/// Hours at which playtime evidence reaches 1.0. A hundred hours is well
/// past finishing most games: a deliberate, sustained choice.
const STRONG_SIGNAL_HOURS: f64 = 100.0;

/// Ceiling of playtime evidence, reached near 320 hours. Without it a
/// single 5,000-hour game would define the whole profile.
const MAX_PLAYTIME_EVIDENCE: f64 = 1.25;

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

/// Evidence of a game the user said they liked: about fifteen recent hours.
const LIKED_EVIDENCE: f64 = 0.6;

/// Summed evidence at which a trait's strength reaches 0.5. One
/// hundred-hour game alone lifts its top tag to 0.4; it takes several
/// games to approach 1, which is what makes breadth beat an outlier.
const STRENGTH_HALF_POINT: f64 = 1.5;

/// Pseudo-games added to the library when estimating how common a trait
/// is, so four games sharing a tag do not make it look "generic".
const PRIOR_GAMES: f64 = 10.0;

/// Assumed share of games carrying an ordinary trait. Most tags sit on a
/// few percent of the catalogue.
const PRIOR_SHARE: f64 = 0.05;

/// Assumed share for traits known to sit on most of the catalogue.
const GENERIC_PRIOR_SHARE: f64 = 0.75;

/// How much of a trait's weight is removed when it is on every game. Not
/// 1.0: a trait on all of a user's games is uninformative *within* their
/// library but still separates candidates in the store.
const GENERIC_DAMPING: f64 = 0.7;

/// Canonical keys of traits that describe most Steam games. They only
/// seed the prior; the user's own library takes over as it grows.
const GENERIC_TRAITS: &[&str] = &[
    "singleplayer",
    "multiplayer",
    "action",
    "adventure",
    "indie",
    "casual",
    "2d",
    "3d",
    "atmospheric",
    "greatsoundtrack",
    "controller",
    "fullcontrollersupport",
    "partialcontrollersupport",
    "earlyaccess",
    "freetoplay",
];

/// Strength removed from the top tag of a disliked game. Half the scale:
/// one bad experience is a real signal, but not proof about a genre.
const DISLIKED_GAME_PENALTY: f64 = 0.5;

/// Evidence in other games at which a tag is fully protected from a
/// disliked game's penalty: roughly one game played for ten recent hours.
const PROTECTING_EVIDENCE: f64 = 0.5;

/// Value of a trait the user loves, likes, dislikes or avoids.
const LOVE_VALUE: f64 = 1.0;
const LIKE_VALUE: f64 = 0.6;
const DISLIKE_VALUE: f64 = -0.6;
const AVOID_VALUE: f64 = -1.0;

/// Weight of a matched taste memory inside a candidate, in units of "top
/// tags". Two makes a stated preference outweigh any single observed
/// trait while leaving room for the rest of the game to matter: a
/// disliked trait lowers a strong match by some thirty points but does
/// not bury it, and a loved trait lifts an otherwise unknown game to
/// about 70.
const MEMORY_WEIGHT: f64 = 2.0;

/// Added to the denominator of the fit, in units of "top tags". Shrinks
/// the fit of candidates described by one or two traits, where a single
/// coincidence would otherwise read as a perfect match.
const SHRINKAGE: f64 = 0.5;

/// Steepness of the mapping from mean strength to the 0..=100 fit. With
/// 1.8, a candidate whose traits average 0.55 (a user's core genre)
/// scores about 88 and one averaging 0.1 about 59.
const FIT_GAIN: f64 = 1.8;

/// Fewest evidence games for the model to be usable. Below three, any
/// "pattern" is one or two games.
const MIN_EVIDENCE_GAMES: u32 = 3;

/// Least summed evidence for the model to be usable: about one strong
/// favourite's worth, spread over those games.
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

/// Evidence a game played for `minutes` provides, before recency.
fn playtime_evidence(minutes: u32) -> f64 {
    if minutes < MIN_SIGNAL_MINUTES {
        return 0.0;
    }
    let hours = f64::from(minutes) / 60.0;
    (hours.ln_1p() / STRONG_SIGNAL_HOURS.ln_1p()).min(MAX_PLAYTIME_EVIDENCE)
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

/// How much a trait tells games apart, 0.3..=1.0.
fn informativeness(key: &str, games_with_trait: u32, evidence_games: u32) -> f64 {
    let prior = if GENERIC_TRAITS.contains(&key) {
        GENERIC_PRIOR_SHARE
    } else {
        PRIOR_SHARE
    };
    let share = (f64::from(games_with_trait) + PRIOR_GAMES * prior)
        / (f64::from(evidence_games) + PRIOR_GAMES);
    1.0 - GENERIC_DAMPING * share * share
}

fn sentiment_value(sentiment: Sentiment) -> f64 {
    match sentiment {
        Sentiment::Love => LOVE_VALUE,
        Sentiment::Like => LIKE_VALUE,
        Sentiment::Dislike => DISLIKE_VALUE,
        Sentiment::Avoid => AVOID_VALUE,
    }
}

/// Order in which equally specific memories win: the most restrictive.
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
            info: 1.0,
            strength: 0.0,
        }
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
    /// Sorted so the first matching rule is the one that wins.
    rules: Vec<TasteRule>,
    feedback: BTreeMap<AppId, Feedback>,
    evidence_games: u32,
    total_evidence: f64,
    played_games: u32,
    played_with_metadata: u32,
    played_minutes: u64,
    covered_minutes: u64,
}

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
        for (key, stat) in &mut traits {
            stat.info = informativeness(key, stat.games, evidence_games);
        }
        apply_dislikes(&mut traits, &games, &feedback, evidence_games);
        for stat in traits.values_mut() {
            let raw = stat.weighted / (stat.weighted + STRENGTH_HALF_POINT);
            stat.strength = (raw - stat.penalty).clamp(-1.0, 1.0);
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
            rules,
            feedback,
            evidence_games,
        };
        for game in &mut games {
            game.vector = model.vector_of(&game.traits);
        }
        model.games = games;
        model
    }

    /// True when play history is rich enough to judge candidates by.
    ///
    /// A private, empty or two-game library is not. Memories still apply
    /// to scores from an unusable model, but callers should not present
    /// those scores as knowledge of the user's taste.
    pub fn is_usable(&self) -> bool {
        self.evidence_games >= MIN_EVIDENCE_GAMES && self.total_evidence >= MIN_TOTAL_EVIDENCE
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
        self.vector_of(&extract(app))
    }

    fn vector_of(&self, traits: &[AppTrait]) -> TraitVector {
        let mut entries: Vec<(String, String, f64)> = traits
            .iter()
            .filter(|t| t.weight > 0.0)
            .map(|t| (t.key.clone(), t.name.clone(), t.weight * self.info(&t.key)))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        TraitVector { entries }
    }

    fn info(&self, key: &str) -> f64 {
        self.traits
            .get(key)
            .map_or_else(|| informativeness(key, 0, self.evidence_games), |s| s.info)
    }

    /// Index of the taste memory that governs a trait name, if any: the
    /// most specific matching subject, then the most restrictive
    /// sentiment, then the most recently updated.
    fn winning_rule(&self, name: &str) -> Option<usize> {
        self.rules
            .iter()
            .position(|rule| rule.matcher.matches(name))
    }

    /// Scores how well a candidate fits the user's taste.
    pub fn score(&self, app: &StoreApp) -> FitScore {
        let mut tally = FitTally::default();
        for candidate in extract(app) {
            match self.winning_rule(&candidate.name) {
                Some(rule) => tally.add_matched(rule, &candidate, self),
                None if candidate.weight > 0.0 => tally.add_observed(&candidate, self),
                None => {}
            }
        }
        tally.finish(app, self)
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
        }
    }

    /// Renders the model for display.
    ///
    /// Each taste memory appears once, under the name of the strongest
    /// trait it governs (or its own subject when history has none), so a
    /// memory about "co-op" does not list four co-op variants. At most
    /// `limit` likes are returned; memories always make the cut.
    pub fn profile(&self, stats: LibraryStats, complete: bool, limit: usize) -> TasteProfile {
        let mut likes = Vec::new();
        let mut dislikes = Vec::new();
        for index in 0..self.rules.len() {
            let entry = self.rule_affinity(index);
            if entry.score > 0.0 {
                likes.push(entry);
            } else {
                dislikes.push(entry);
            }
        }
        let remembered = likes.len();
        for stat in self.traits.values() {
            if self.winning_rule(&stat.name).is_some() {
                continue;
            }
            let entry = history_affinity(stat);
            if entry.score >= PROFILE_MIN_SCORE && stat.games > 0 {
                likes.push(entry);
            } else if entry.score <= -PROFILE_MIN_SCORE {
                dislikes.push(entry);
            }
        }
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
        }
    }

    /// The profile entry of one taste memory.
    fn rule_affinity(&self, index: usize) -> TraitAffinity {
        let rule = &self.rules[index];
        let governed = self
            .traits
            .values()
            .filter(|stat| stat.games > 0 && self.winning_rule(&stat.name) == Some(index))
            .max_by(|a, b| {
                a.weighted
                    .total_cmp(&b.weighted)
                    .then_with(|| b.name.cmp(&a.name))
            });
        let history = governed.map_or(0.0, TraitStat::affinity);
        let score = match rule.sentiment {
            Sentiment::Like => LIKE_VALUE.max(history),
            other => sentiment_value(other),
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
    fn add_observed(&mut self, candidate: &AppTrait, model: &TasteModel) {
        let stat = model.traits.get(&candidate.key);
        let strength = stat.map_or(0.0, |s| s.strength);
        let weight = candidate.weight * model.info(&candidate.key);
        self.numerator += weight * strength;
        self.denominator += weight;
        let memories = match stat {
            Some(s) if strength >= LIKED_TRAIT_MIN => s.boosted_by.clone(),
            Some(s) if strength <= DISLIKED_TRAIT_MAX => s.penalty_memory.iter().cloned().collect(),
            _ => return,
        };
        self.observed
            .push((weight * strength, candidate.name.clone(), memories));
    }

    fn add_matched(&mut self, rule: usize, candidate: &AppTrait, model: &TasteModel) {
        let strength = model.traits.get(&candidate.key).map_or(0.0, |s| s.strength);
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
    let mean = numerator / (denominator.max(0.0) + SHRINKAGE);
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
    // Oldest first, so a newer verdict on the same game replaces an older one.
    active.sort_by(|a, b| {
        a.updated_at
            .cmp(&b.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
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
    rules.sort_by(|a, b| {
        b.matcher
            .specificity()
            .cmp(&a.matcher.specificity())
            .then_with(|| severity(b.sentiment).cmp(&severity(a.sentiment)))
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
            stat.weighted += game.evidence * source.weight;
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
    evidence_games: u32,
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
            let stat = traits.entry(tag.key.clone()).or_insert_with(|| {
                let mut stat = TraitStat::new(tag);
                stat.info = informativeness(&tag.key, 0, evidence_games);
                stat
            });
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
    fn playtime_has_diminishing_returns() {
        assert_eq!(playtime_evidence(0), 0.0);
        assert_eq!(playtime_evidence(29), 0.0, "under 30 minutes is no signal");
        let two_hours = playtime_evidence(120);
        assert!(two_hours > 0.2 && two_hours < 0.3, "{two_hours}");
        assert!((playtime_evidence(100 * 60) - 1.0).abs() < 1e-9);
        assert_eq!(playtime_evidence(5_000 * 60), MAX_PLAYTIME_EVIDENCE);
        // Doubling hours adds less each time.
        let step1 = playtime_evidence(20 * 60) - playtime_evidence(10 * 60);
        let step2 = playtime_evidence(40 * 60) - playtime_evidence(20 * 60);
        assert!(step1 > 0.0 && (step1 - step2).abs() < 0.02);
        assert!(playtime_evidence(200 * 60) - playtime_evidence(100 * 60) < 0.2);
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
    fn generic_trait_keys_are_canonical() {
        for key in GENERIC_TRAITS {
            assert_eq!(&crate::traits::canonical(key), key);
        }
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
        // 800 hours in one game against the same 800 hours over eight games.
        let outlier = vec![played(1, "One", 800, 0)];
        let outlier_apps = vec![store_app(1, "One", &["Roguelike"])];
        let broad: Vec<OwnedGame> = (1..=8).map(|i| played(i, "Many", 100, 0)).collect();
        let broad_apps: Vec<StoreApp> = (1..=8)
            .map(|i| store_app(i, "Many", &["Roguelike"]))
            .collect();
        let single = TasteModel::build(&outlier, &outlier_apps, &[], NOW);
        let many = TasteModel::build(&broad, &broad_apps, &[], NOW);
        assert!(strength(&many, "roguelike") > strength(&single, "roguelike") + 0.3);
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
    fn traits_on_most_of_the_library_are_damped() {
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

        let (games, apps) = souls_fan();
        assert!(!TasteModel::build(&games[..2], &apps, &[], NOW).is_usable());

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
    fn the_more_specific_memory_wins() {
        let memories = [
            taste("broad", "horror", Sentiment::Avoid),
            taste("narrow", "survival horror", Sentiment::Love),
        ];
        let model = TasteModel::build(&[], &[], &memories, NOW);
        let narrow = model.score(&store_app(1, "Dread", &["Survival Horror", "Crafting"]));
        assert!(narrow.blocked.is_none());
        assert!(narrow.score > 60);
        let both = model.score(&store_app(2, "Fear", &["Horror", "Survival Horror"]));
        assert_eq!(
            both.blocked.map(|b| b.memory_id),
            Some(MemoryId("broad".into()))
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
