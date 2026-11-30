//! Drives the SQLite store and the reference store with the same long,
//! pseudo-random sequence of operations and requires identical answers.
//!
//! The hand-written scenarios pin down the cases someone thought of; this
//! catches the interactions nobody did (replace, then update, then expire,
//! then filter). The sequence is seeded, so a failure reproduces.

use steam_mcp_core::memory::{
    Memory, MemoryFilter, MemoryId, MemoryKind, MemoryPatch, MemorySource, NewMemory, Rule,
    Sentiment,
};
use steam_mcp_core::model::UnixSeconds;
use steam_mcp_core::ports::{Clock, MemoryStore};
use steam_mcp_core::{Error, SteamId};
use steam_mcp_storage::SqliteMemoryStore;

use crate::reference_memory::ReferenceMemoryStore;
use crate::support::{alice, bob, budget_rule, clock, in_memory_db, taste_rule};

const STEPS: usize = 1_500;

/// A small linear congruential generator: deterministic and dependency-free.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % bound as u64) as usize
    }

    fn pick<T: Clone>(&mut self, options: &[T]) -> T {
        options[self.below(options.len())].clone()
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

/// Few distinct texts and subjects, so that saves collide often.
const TEXTS: &[&str] = &[
    "plays on the couch",
    "Plays On The Couch",
    "short sessions only",
    "SHORT sessions only",
    "100% completionist",
    "snake_case",
    "Ärger",
    "ärger",
    "",
    "it's complicated",
];

const QUERIES: &[&str] = &["", "couch", "SESSIONS", "%", "_", "ä", "'", "absent"];

fn random_rule(random: &mut Random) -> Option<Rule> {
    let sentiment = random.pick(&[Sentiment::Love, Sentiment::Like, Sentiment::Avoid]);
    match random.below(7) {
        0 | 1 => None,
        2 => Some(taste_rule("Roguelike", sentiment)),
        3 => Some(taste_rule("rogue-like", sentiment)),
        4 => Some(taste_rule("Horror", sentiment)),
        5 => Some(budget_rule(1_000 + random.below(3) as u64 * 1_000)),
        _ => Some(Rule::MinDiscount {
            percent: random.below(4) as u8 * 25,
        }),
    }
}

fn random_expiry(random: &mut Random, now: UnixSeconds) -> Option<UnixSeconds> {
    match random.below(4) {
        0 => Some(now + random.below(20) as i64),
        1 => Some(now - 1),
        _ => None,
    }
}

/// A memory without its id, which legitimately differs between the stores.
fn content(memory: &Memory) -> Memory {
    Memory {
        id: MemoryId(String::new()),
        ..memory.clone()
    }
}

/// Outcome of an operation in a form that can be compared across stores:
/// errors by their message, since both stores must reject for the same reason.
fn comparable<T>(result: Result<T, Error>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

/// Ids the two stores assigned to the same logical memory. Stale pairs
/// (deleted or replaced memories) stay in the list on purpose, so that
/// operations on ids that no longer exist are exercised too.
#[derive(Default)]
struct Pairs(Vec<(MemoryId, MemoryId)>);

impl Pairs {
    fn record(&mut self, sqlite: &Memory, reference: &Memory) {
        self.0.push((sqlite.id.clone(), reference.id.clone()));
    }

    /// Asserts both memories are the same logical memory with equal content.
    #[track_caller]
    fn assert_same(&self, sqlite: &Memory, reference: &Memory, step: usize) {
        assert_eq!(content(sqlite), content(reference), "step {step}");
        assert!(
            self.0
                .iter()
                .any(|(s, r)| s == &sqlite.id && r == &reference.id),
            "step {step}: the stores returned different memories with equal content"
        );
    }

    #[track_caller]
    fn assert_same_optional(
        &self,
        sqlite: &Option<Memory>,
        reference: &Option<Memory>,
        step: usize,
    ) {
        match (sqlite, reference) {
            (Some(sqlite), Some(reference)) => self.assert_same(sqlite, reference, step),
            (None, None) => {}
            _ => panic!("step {step}: sqlite returned {sqlite:?}, reference {reference:?}"),
        }
    }
}

#[tokio::test]
async fn sqlite_and_reference_agree_on_a_long_random_history() {
    let clock = clock();
    let sqlite = SqliteMemoryStore::new(in_memory_db(&clock).await);
    let reference = ReferenceMemoryStore::new(clock.clone());
    let users: [SteamId; 2] = [alice(), bob()];
    let mut random = Random(0x5EED_CAFE);
    let mut pairs = Pairs::default();

    for step in 0..STEPS {
        // Often stay within the same second, so ordering ties are common.
        if random.chance(3) {
            clock.advance(1 + random.below(5) as i64);
        }
        let now = clock.now();
        let user = random.pick(&users);

        match random.below(10) {
            0..=3 => {
                let new = NewMemory {
                    text: random.pick(TEXTS).to_owned(),
                    rule: random_rule(&mut random),
                    source: random.pick(&[MemorySource::Conversation, MemorySource::Ui]),
                    expires_at: random_expiry(&mut random, now),
                };
                let from_sqlite = comparable(sqlite.save(user, new.clone()).await);
                let from_reference = comparable(reference.save(user, new).await);
                match (from_sqlite, from_reference) {
                    (Ok(s), Ok(r)) => {
                        pairs.record(&s.memory, &r.memory);
                        pairs.assert_same(&s.memory, &r.memory, step);
                        pairs.assert_same_optional(&s.replaced, &r.replaced, step);
                    }
                    (s, r) => assert_eq!(s.err(), r.err(), "step {step}"),
                }
            }
            4 | 5 if !pairs.0.is_empty() => {
                let (sqlite_id, reference_id) = random.pick(&pairs.0);
                let patch = MemoryPatch {
                    text: random.chance(2).then(|| random.pick(TEXTS).to_owned()),
                    rule: random.chance(2).then(|| random_rule(&mut random)),
                    expires_at: random.chance(2).then(|| random_expiry(&mut random, now)),
                };
                let from_sqlite = comparable(sqlite.update(user, &sqlite_id, patch.clone()).await);
                let from_reference = comparable(reference.update(user, &reference_id, patch).await);
                match (from_sqlite, from_reference) {
                    (Ok(s), Ok(r)) => pairs.assert_same_optional(&s, &r, step),
                    (s, r) => assert_eq!(s.err(), r.err(), "step {step}"),
                }
            }
            6 if !pairs.0.is_empty() => {
                let (sqlite_id, reference_id) = random.pick(&pairs.0);
                let from_sqlite = sqlite.delete(user, &sqlite_id).await.expect("delete");
                let from_reference = reference.delete(user, &reference_id).await.expect("delete");
                pairs.assert_same_optional(&from_sqlite, &from_reference, step);
            }
            7 if !pairs.0.is_empty() => {
                let (sqlite_id, reference_id) = random.pick(&pairs.0);
                let from_sqlite = sqlite.get(user, &sqlite_id).await.expect("get");
                let from_reference = reference.get(user, &reference_id).await.expect("get");
                pairs.assert_same_optional(&from_sqlite, &from_reference, step);
            }
            8 if random.chance(40) => {
                let from_sqlite = sqlite.delete_all(user).await.expect("delete all");
                let from_reference = reference.delete_all(user).await.expect("delete all");
                assert_eq!(from_sqlite, from_reference, "step {step}");
            }
            _ => {
                let filter = MemoryFilter {
                    kind: random.chance(2).then(|| {
                        random.pick(&[
                            MemoryKind::Note,
                            MemoryKind::Taste,
                            MemoryKind::Constraint,
                            MemoryKind::GameFeedback,
                        ])
                    }),
                    query: random.chance(2).then(|| random.pick(QUERIES).to_owned()),
                    include_expired: random.chance(2),
                };
                let from_sqlite = sqlite.list(user, &filter).await.expect("list");
                let from_reference = reference.list(user, &filter).await.expect("list");
                assert_eq!(
                    from_sqlite.len(),
                    from_reference.len(),
                    "step {step}, filter {filter:?}"
                );
                // Position by position: the same memories in the same order.
                for (s, r) in from_sqlite.iter().zip(&from_reference) {
                    pairs.assert_same(s, r, step);
                }
            }
        }
    }

    // The history must have been interesting, or the test proves little.
    let remaining = reference
        .list(alice(), &MemoryFilter::default())
        .await
        .expect("list");
    assert!(
        pairs.0.len() > 200,
        "only {} saves succeeded",
        pairs.0.len()
    );
    assert!(!remaining.is_empty());
}
