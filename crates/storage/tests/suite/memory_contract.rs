//! Behaviour every `MemoryStore` must have, run against SQLite and against
//! the in-memory reference store.

use std::sync::Arc;

use steam_mcp_core::AppId;
use steam_mcp_core::memory::{
    MAX_MEMORIES_PER_USER, MAX_MEMORY_TEXT_CHARS, Memory, MemoryFilter, MemoryId, MemoryKind,
    MemoryPatch, MemorySource, NewMemory, RecommendationLogEntry, RecommendationOutcome, Sentiment,
};
use steam_mcp_core::ports::MemoryStore;
use steam_mcp_core::testing::FixedClock;
use steam_mcp_storage::SqliteMemoryStore;

use crate::reference_memory::ReferenceMemoryStore;
use crate::support::{
    T0, alice, assert_invalid_input, bob, budget_rule, clock, every_rule, everything, in_memory_db,
    matching, note, run_against_both, taste, taste_rule, with_rule,
};

struct Fixture {
    clock: Arc<FixedClock>,
    store: Box<dyn MemoryStore>,
}

impl Fixture {
    async fn sqlite() -> Self {
        let clock = clock();
        let store = Box::new(SqliteMemoryStore::new(in_memory_db(&clock).await));
        Fixture { clock, store }
    }

    fn reference() -> Self {
        let clock = clock();
        let store = Box::new(ReferenceMemoryStore::new(clock.clone()));
        Fixture { clock, store }
    }
}

run_against_both!(Fixture:
    save_trims_stamps_and_returns_the_memory,
    lists_newest_first,
    same_dedup_key_replaces_and_keeps_created_at,
    notes_replace_on_ascii_case_insensitive_text,
    invalid_text_is_rejected,
    limit_is_enforced_per_user,
    update_patches_only_what_is_given,
    update_of_unknown_id_is_none,
    update_cannot_take_another_memorys_subject,
    delete_returns_the_memory_once,
    delete_all_removes_memories_and_log,
    expired_memories_are_hidden_unless_asked_for,
    filters_by_kind,
    query_is_a_literal_case_insensitive_substring,
    unicode_and_hostile_text_round_trips,
    every_rule_variant_round_trips,
    users_cannot_see_or_touch_each_others_memories,
    recommendation_log_is_newest_first_and_per_user,
    a_lasting_memory_replaces_a_lasting_one,
    a_temporary_memory_shadows_a_lasting_one_and_never_removes_it,
    a_lasting_memory_replaces_lasting_and_temporary_ones,
    a_temporary_memory_replaces_only_temporary_ones_it_outlasts,
    temporary_notes_shadow_lasting_notes,
    update_may_not_create_a_second_lasting_memory_on_a_subject,
    lapsed_memories_do_not_count_toward_the_limit,
);

async fn list_all(store: &dyn MemoryStore) -> Vec<Memory> {
    store.list(alice(), &everything()).await.expect("list")
}

fn texts(memories: &[Memory]) -> Vec<&str> {
    memories.iter().map(|m| m.text.as_str()).collect()
}

async fn save_trims_stamps_and_returns_the_memory(store: &dyn MemoryStore, clock: &FixedClock) {
    let mut new = note("  I mostly play on the couch  ");
    new.source = MemorySource::Ui;
    new.expires_at = Some(T0 + 100);
    let saved = store.save(alice(), new).await.expect("save");

    assert_eq!(saved.replaced, None);
    let memory = saved.memory;
    assert_eq!(memory.text, "I mostly play on the couch");
    assert_eq!(memory.rule, None);
    assert_eq!(memory.source, MemorySource::Ui);
    assert_eq!(memory.created_at, T0);
    assert_eq!(memory.updated_at, T0);
    assert_eq!(memory.expires_at, Some(T0 + 100));

    clock.advance(5);
    let fetched = store.get(alice(), &memory.id).await.expect("get");
    assert_eq!(fetched, Some(memory));
}

async fn lists_newest_first(store: &dyn MemoryStore, clock: &FixedClock) {
    store.save(alice(), note("first")).await.expect("save");
    clock.advance(10);
    // Two memories within the same second: the later save still comes first.
    store.save(alice(), note("second")).await.expect("save");
    store.save(alice(), note("third")).await.expect("save");
    clock.advance(10);
    store.save(alice(), note("fourth")).await.expect("save");

    assert_eq!(
        texts(&list_all(store).await),
        ["fourth", "third", "second", "first"]
    );

    // Updating moves a memory to the front without changing its identity.
    clock.advance(10);
    let first = list_all(store).await.pop().expect("oldest");
    store
        .update(
            alice(),
            &first.id,
            MemoryPatch {
                text: Some("first, edited".to_owned()),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update");
    assert_eq!(
        texts(&list_all(store).await),
        ["first, edited", "fourth", "third", "second"]
    );
}

async fn same_dedup_key_replaces_and_keeps_created_at(store: &dyn MemoryStore, clock: &FixedClock) {
    let first = store
        .save(alice(), taste("Roguelike", Sentiment::Like))
        .await
        .expect("save")
        .memory;
    store
        .save(alice(), taste("Co-op", Sentiment::Love))
        .await
        .expect("save");

    clock.advance(60);
    // A different spelling of the same subject and a different sentiment.
    let second = store
        .save(alice(), taste("rogue-like", Sentiment::Avoid))
        .await
        .expect("save");

    assert_eq!(second.replaced.as_ref(), Some(&first));
    assert_ne!(second.memory.id, first.id);
    assert_eq!(second.memory.created_at, T0, "created_at is inherited");
    assert_eq!(second.memory.updated_at, T0 + 60);
    assert_eq!(
        second.memory.rule,
        Some(taste_rule("rogue-like", Sentiment::Avoid))
    );

    assert_eq!(store.get(alice(), &first.id).await.expect("get"), None);
    let all = list_all(store).await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], second.memory);

    // Singleton rules such as the budget behave the same way.
    store
        .save(alice(), with_rule("at most 20", budget_rule(2_000)))
        .await
        .expect("save");
    let raised = store
        .save(alice(), with_rule("at most 40", budget_rule(4_000)))
        .await
        .expect("save");
    assert_eq!(
        raised.replaced.map(|m| m.text),
        Some("at most 20".to_owned())
    );
    assert_eq!(list_all(store).await.len(), 3);
}

async fn notes_replace_on_ascii_case_insensitive_text(store: &dyn MemoryStore, clock: &FixedClock) {
    let first = store
        .save(alice(), note("Only on weekends"))
        .await
        .expect("save")
        .memory;
    clock.advance(1);
    let again = store
        .save(alice(), note("ONLY on Weekends"))
        .await
        .expect("save");
    assert_eq!(again.replaced, Some(first));
    assert_eq!(again.memory.text, "ONLY on Weekends");
    assert_eq!(again.memory.created_at, T0);

    // Folding is ASCII-only: these two differ in a non-ASCII letter's case.
    store.save(alice(), note("ärger")).await.expect("save");
    let upper = store.save(alice(), note("ÄRGER")).await.expect("save");
    assert_eq!(upper.replaced, None);

    // A memory with a rule is never a duplicate of a note with its text.
    let ruled = store
        .save(
            alice(),
            with_rule("only on weekends", taste_rule("Weekend", Sentiment::Like)),
        )
        .await
        .expect("save");
    assert_eq!(ruled.replaced, None);
    assert_eq!(list_all(store).await.len(), 4);
}

async fn invalid_text_is_rejected(store: &dyn MemoryStore, _clock: &FixedClock) {
    assert_invalid_input(store.save(alice(), note("   ")).await);
    assert_invalid_input(
        store
            .save(alice(), note(&"x".repeat(MAX_MEMORY_TEXT_CHARS + 1)))
            .await,
    );
    assert_invalid_input(store.save(alice(), note("bell\u{0007}")).await);
    assert!(list_all(store).await.is_empty());

    // The limit counts characters, not bytes.
    let longest = "é".repeat(MAX_MEMORY_TEXT_CHARS);
    let saved = store.save(alice(), note(&longest)).await.expect("save");
    assert_eq!(saved.memory.text, longest);
}

async fn limit_is_enforced_per_user(store: &dyn MemoryStore, _clock: &FixedClock) {
    for i in 0..MAX_MEMORIES_PER_USER - 1 {
        store
            .save(alice(), note(&format!("note {i}")))
            .await
            .expect("save below the limit");
    }
    let budget = store
        .save(alice(), with_rule("at most 20", budget_rule(2_000)))
        .await
        .expect("save the last one that fits")
        .memory;
    assert_eq!(list_all(store).await.len(), MAX_MEMORIES_PER_USER);

    assert_invalid_input(store.save(alice(), note("one too many")).await);
    assert_eq!(list_all(store).await.len(), MAX_MEMORIES_PER_USER);

    // Replacing does not add a row, so it still works at the limit.
    let replaced = store
        .save(alice(), with_rule("at most 40", budget_rule(4_000)))
        .await
        .expect("replace at the limit");
    assert_eq!(replaced.replaced.map(|m| m.id), Some(budget.id));
    store
        .save(alice(), note("NOTE 7"))
        .await
        .expect("replace a note at the limit");

    // The limit is per user.
    store.save(bob(), note("mine")).await.expect("other user");

    // Forgetting one makes room again.
    store
        .delete(alice(), &replaced.memory.id)
        .await
        .expect("delete")
        .expect("existed");
    store
        .save(alice(), note("fits again"))
        .await
        .expect("save after delete");
    assert_invalid_input(store.save(alice(), note("but not this")).await);
}

async fn update_patches_only_what_is_given(store: &dyn MemoryStore, clock: &FixedClock) {
    let original = store
        .save(alice(), taste("Horror", Sentiment::Dislike))
        .await
        .expect("save")
        .memory;

    clock.advance(30);
    let untouched = store
        .update(alice(), &original.id, MemoryPatch::default())
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(
        untouched,
        Memory {
            updated_at: T0 + 30,
            ..original.clone()
        },
        "an empty patch only bumps updated_at"
    );

    clock.advance(30);
    let patched = store
        .update(
            alice(),
            &original.id,
            MemoryPatch {
                text: Some("  no jump scares  ".to_owned()),
                rule: Some(Some(taste_rule("Horror", Sentiment::Avoid))),
                expires_at: Some(Some(T0 + 1_000)),
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(
        patched,
        Memory {
            id: original.id.clone(),
            text: "no jump scares".to_owned(),
            rule: Some(taste_rule("Horror", Sentiment::Avoid)),
            source: original.source,
            created_at: T0,
            updated_at: T0 + 60,
            expires_at: Some(T0 + 1_000),
        }
    );
    assert_eq!(
        store.get(alice(), &original.id).await.expect("get"),
        Some(patched.clone())
    );

    // `Some(None)` clears; the memory becomes a note that never expires.
    let cleared = store
        .update(
            alice(),
            &original.id,
            MemoryPatch {
                text: None,
                rule: Some(None),
                expires_at: Some(None),
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(cleared.rule, None);
    assert_eq!(cleared.expires_at, None);
    assert_eq!(cleared.kind(), MemoryKind::Note);
    assert_eq!(cleared.text, "no jump scares");

    // Its subject is free again for another memory.
    let reused = store
        .save(alice(), taste("horror", Sentiment::Like))
        .await
        .expect("save");
    assert_eq!(reused.replaced, None);

    // A rejected patch changes nothing.
    assert_invalid_input(
        store
            .update(
                alice(),
                &original.id,
                MemoryPatch {
                    text: Some(String::new()),
                    expires_at: Some(Some(1)),
                    ..MemoryPatch::default()
                },
            )
            .await,
    );
    assert_eq!(
        store.get(alice(), &original.id).await.expect("get"),
        Some(cleared)
    );
}

async fn update_of_unknown_id_is_none(store: &dyn MemoryStore, _clock: &FixedClock) {
    let unknown = MemoryId("mem_doesnotexist".to_owned());
    let patch = MemoryPatch {
        // Even an invalid patch reports "not found" for an unknown id.
        text: Some(String::new()),
        ..MemoryPatch::default()
    };
    assert_eq!(
        store
            .update(alice(), &unknown, patch)
            .await
            .expect("update"),
        None
    );
}

async fn update_cannot_take_another_memorys_subject(store: &dyn MemoryStore, clock: &FixedClock) {
    let roguelike = store
        .save(alice(), taste("Roguelike", Sentiment::Like))
        .await
        .expect("save")
        .memory;
    let horror = store
        .save(alice(), taste("Horror", Sentiment::Avoid))
        .await
        .expect("save")
        .memory;
    let plain = store
        .save(alice(), note("a note"))
        .await
        .expect("save")
        .memory;

    clock.advance(10);
    let steal = MemoryPatch {
        rule: Some(Some(taste_rule("rogue like", Sentiment::Love))),
        ..MemoryPatch::default()
    };
    assert_invalid_input(store.update(alice(), &horror.id, steal.clone()).await);
    assert_invalid_input(store.update(alice(), &plain.id, steal.clone()).await);

    // Nothing moved or changed.
    assert_eq!(list_all(store).await, [plain, horror, roguelike.clone()]);

    // Changing a memory within its own subject is not a clash with itself.
    let own = store
        .update(alice(), &roguelike.id, steal)
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(own.rule, Some(taste_rule("rogue like", Sentiment::Love)));

    // Another user holding the subject is irrelevant.
    let theirs = store
        .save(bob(), taste("Horror", Sentiment::Love))
        .await
        .expect("save")
        .memory;
    let moved = store
        .update(
            bob(),
            &theirs.id,
            MemoryPatch {
                rule: Some(Some(taste_rule("Roguelike", Sentiment::Dislike))),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update");
    assert!(moved.is_some());
}

async fn delete_returns_the_memory_once(store: &dyn MemoryStore, _clock: &FixedClock) {
    let keep = store
        .save(alice(), note("keep"))
        .await
        .expect("save")
        .memory;
    let gone = store
        .save(alice(), taste("Puzzle", Sentiment::Like))
        .await
        .expect("save")
        .memory;

    assert_eq!(
        store.delete(alice(), &gone.id).await.expect("delete"),
        Some(gone.clone())
    );
    assert_eq!(store.delete(alice(), &gone.id).await.expect("delete"), None);
    assert_eq!(store.get(alice(), &gone.id).await.expect("get"), None);
    assert_eq!(list_all(store).await, [keep]);
}

async fn delete_all_removes_memories_and_log(store: &dyn MemoryStore, _clock: &FixedClock) {
    for user in [alice(), bob()] {
        store.save(user, note("one")).await.expect("save");
        store
            .save(user, taste("Puzzle", Sentiment::Like))
            .await
            .expect("save");
        store
            .log_recommendations(user, &[shown(620, T0)])
            .await
            .expect("log");
    }

    assert_eq!(store.delete_all(alice()).await.expect("delete all"), 2);
    assert!(list_all(store).await.is_empty());
    assert!(
        store
            .recommendations_since(alice(), 0)
            .await
            .expect("log")
            .is_empty()
    );
    assert_eq!(store.delete_all(alice()).await.expect("delete all"), 0);

    assert_eq!(
        store.list(bob(), &everything()).await.expect("list").len(),
        2
    );
    assert_eq!(
        store
            .recommendations_since(bob(), 0)
            .await
            .expect("log")
            .len(),
        1
    );
}

async fn expired_memories_are_hidden_unless_asked_for(store: &dyn MemoryStore, clock: &FixedClock) {
    let expiring = |text: &str, at| NewMemory {
        expires_at: Some(at),
        ..note(text)
    };
    store.save(alice(), note("forever")).await.expect("save");
    let soon = store
        .save(alice(), expiring("until soon", T0 + 100))
        .await
        .expect("save")
        .memory;
    store
        .save(alice(), expiring("until later", T0 + 200))
        .await
        .expect("save");

    let active = |store| async move {
        let listed = MemoryStore::list(store, alice(), &MemoryFilter::default())
            .await
            .expect("list");
        listed.into_iter().map(|m| m.text).collect::<Vec<_>>()
    };

    clock.set(T0 + 99);
    assert_eq!(
        active(store).await,
        ["until later", "until soon", "forever"]
    );

    // The expiry instant itself is already expired.
    clock.set(T0 + 100);
    assert_eq!(active(store).await, ["until later", "forever"]);

    clock.set(T0 + 10_000);
    assert_eq!(active(store).await, ["forever"]);
    assert_eq!(list_all(store).await.len(), 3);

    // Expiry hides a memory from listing but it still exists: it can be
    // fetched, it still owns its text, and it can be renewed.
    assert_eq!(
        store.get(alice(), &soon.id).await.expect("get"),
        Some(soon.clone())
    );
    let renewed = store
        .update(
            alice(),
            &soon.id,
            MemoryPatch {
                expires_at: Some(Some(T0 + 20_000)),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(renewed.expires_at, Some(T0 + 20_000));
    assert_eq!(active(store).await, ["until soon", "forever"]);

    let again = store
        .save(alice(), note("UNTIL LATER"))
        .await
        .expect("save");
    assert_eq!(
        again.replaced.map(|m| m.text),
        Some("until later".to_owned()),
        "an expired note is still replaced rather than duplicated"
    );
}

async fn filters_by_kind(store: &dyn MemoryStore, _clock: &FixedClock) {
    store.save(alice(), note("a note")).await.expect("save");
    for (index, rule) in every_rule().into_iter().enumerate() {
        store
            .save(alice(), with_rule(&format!("rule {index}"), rule))
            .await
            .expect("save");
    }

    let of_kind = |kind| async move {
        let filter = MemoryFilter {
            kind: Some(kind),
            ..MemoryFilter::default()
        };
        let listed = store.list(alice(), &filter).await.expect("list");
        assert!(listed.iter().all(|m| m.kind() == kind));
        listed.into_iter().map(|m| m.text).collect::<Vec<_>>()
    };
    assert_eq!(of_kind(MemoryKind::Note).await, ["a note"]);
    assert_eq!(of_kind(MemoryKind::Taste).await, ["rule 0"]);
    assert_eq!(
        of_kind(MemoryKind::Constraint).await,
        ["rule 4", "rule 3", "rule 2", "rule 1"]
    );
    assert_eq!(of_kind(MemoryKind::GameFeedback).await, ["rule 5"]);

    // Filters combine.
    let filter = MemoryFilter {
        kind: Some(MemoryKind::Constraint),
        query: Some("RULE 3".to_owned()),
        include_expired: false,
    };
    let listed = store.list(alice(), &filter).await.expect("list");
    assert_eq!(texts(&listed), ["rule 3"]);
}

async fn query_is_a_literal_case_insensitive_substring(
    store: &dyn MemoryStore,
    _clock: &FixedClock,
) {
    for text in [
        "100% completion or nothing",
        "snake_case names annoy me",
        "it's fine if it's short",
        "Ärger mit Launchern",
        "back\\slash",
        "plain",
    ] {
        store.save(alice(), note(text)).await.expect("save");
    }

    let find = |query: &'static str| async move {
        let listed = store.list(alice(), &matching(query)).await.expect("list");
        listed.into_iter().map(|m| m.text).collect::<Vec<_>>()
    };

    assert_eq!(find("COMPLETION").await, ["100% completion or nothing"]);
    assert_eq!(find("plain").await, ["plain"]);
    assert!(find("absent").await.is_empty());
    assert_eq!(
        find("").await.len(),
        6,
        "the empty query matches everything"
    );

    // `%` and `_` are LIKE wildcards in SQL; here they are ordinary characters.
    assert_eq!(find("%").await, ["100% completion or nothing"]);
    assert_eq!(find("100%").await, ["100% completion or nothing"]);
    assert!(find("1%n").await.is_empty());
    assert!(find("%plain%").await.is_empty());
    assert_eq!(find("_").await, ["snake_case names annoy me"]);
    assert_eq!(find("e_c").await, ["snake_case names annoy me"]);
    assert!(find("s_ake").await.is_empty());
    assert!(find("pl_in").await.is_empty());

    // Quotes and backslashes neither break the statement nor escape anything.
    assert_eq!(find("'").await, ["it's fine if it's short"]);
    assert_eq!(find("it's").await, ["it's fine if it's short"]);
    assert!(find("' OR '1'='1").await.is_empty());
    assert_eq!(find("\\").await, ["back\\slash"]);

    // Case folding covers non-ASCII letters.
    assert_eq!(find("ärger").await, ["Ärger mit Launchern"]);
    assert_eq!(find("ÄRGER MIT").await, ["Ärger mit Launchern"]);
}

async fn unicode_and_hostile_text_round_trips(store: &dyn MemoryStore, _clock: &FixedClock) {
    let texts = [
        "日本語のゲームが好き 🎮",
        "line one\nline two",
        "Zoë's \"favourite\" café ☕ — naïve façade",
        "'; DROP TABLE memories; --",
        "100% of_the 'time' \\ %s %% ? ?1 :name @x $y",
        "e\u{0301} combining and 👨‍👩‍👧 joined",
    ];
    let mut ids = Vec::new();
    for text in texts {
        let saved = store.save(alice(), note(text)).await.expect("save");
        assert_eq!(saved.memory.text, text);
        ids.push(saved.memory.id);
    }
    for (id, text) in ids.iter().zip(texts) {
        let fetched = store.get(alice(), id).await.expect("get").expect("exists");
        assert_eq!(fetched.text, text);
    }
    assert_eq!(list_all(store).await.len(), texts.len());

    // The same goes for free text inside rules.
    let subject = "Metroidvania'; DELETE FROM memories; -- 城";
    let saved = store
        .save(
            alice(),
            with_rule("likes it", taste_rule(subject, Sentiment::Like)),
        )
        .await
        .expect("save");
    let fetched = store
        .get(alice(), &saved.memory.id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(fetched.rule, Some(taste_rule(subject, Sentiment::Like)));
    assert_eq!(list_all(store).await.len(), texts.len() + 1);
}

async fn every_rule_variant_round_trips(store: &dyn MemoryStore, _clock: &FixedClock) {
    let mut saved = Vec::new();
    for (index, rule) in every_rule().into_iter().enumerate() {
        let memory = store
            .save(alice(), with_rule(&format!("rule {index}"), rule.clone()))
            .await
            .expect("save")
            .memory;
        assert_eq!(memory.rule, Some(rule));
        saved.push(memory);
    }
    for memory in &saved {
        assert_eq!(
            store.get(alice(), &memory.id).await.expect("get").as_ref(),
            Some(memory)
        );
    }
    saved.reverse();
    assert_eq!(list_all(store).await, saved);
}

async fn users_cannot_see_or_touch_each_others_memories(
    store: &dyn MemoryStore,
    clock: &FixedClock,
) {
    let mine = store
        .save(alice(), taste("Roguelike", Sentiment::Love))
        .await
        .expect("save")
        .memory;
    let my_note = store
        .save(alice(), note("private note"))
        .await
        .expect("save")
        .memory;
    clock.advance(10);

    // The other user knows the exact ids and still gets nowhere.
    assert_eq!(store.get(bob(), &mine.id).await.expect("get"), None);
    assert_eq!(
        store
            .update(
                bob(),
                &mine.id,
                MemoryPatch {
                    text: Some("hijacked".to_owned()),
                    rule: Some(None),
                    expires_at: Some(Some(1)),
                },
            )
            .await
            .expect("update"),
        None
    );
    assert_eq!(store.delete(bob(), &mine.id).await.expect("delete"), None);
    assert_eq!(
        store.delete(bob(), &my_note.id).await.expect("delete"),
        None
    );
    assert!(
        store
            .list(bob(), &everything())
            .await
            .expect("list")
            .is_empty()
    );
    assert!(
        store
            .list(bob(), &matching("private"))
            .await
            .expect("list")
            .is_empty()
    );

    // The same subject and the same note text belong to each user separately.
    let theirs = store
        .save(bob(), taste("Roguelike", Sentiment::Avoid))
        .await
        .expect("save");
    assert_eq!(theirs.replaced, None);
    let their_note = store.save(bob(), note("PRIVATE NOTE")).await.expect("save");
    assert_eq!(their_note.replaced, None);

    assert_eq!(store.delete_all(bob()).await.expect("delete all"), 2);

    // The owner's data is exactly as it was.
    assert_eq!(list_all(store).await, [my_note, mine]);
}

fn shown(app_id: u32, at: i64) -> RecommendationLogEntry {
    RecommendationLogEntry {
        app_id: AppId(app_id),
        at,
        outcome: RecommendationOutcome::Shown,
    }
}

async fn recommendation_log_is_newest_first_and_per_user(
    store: &dyn MemoryStore,
    _clock: &FixedClock,
) {
    let dismissed = RecommendationLogEntry {
        app_id: AppId(20),
        at: T0 + 20,
        outcome: RecommendationOutcome::Dismissed,
    };
    let accepted = RecommendationLogEntry {
        app_id: AppId(21),
        at: T0 + 20,
        outcome: RecommendationOutcome::Accepted,
    };
    store
        .log_recommendations(alice(), &[shown(10, T0 + 10), dismissed.clone()])
        .await
        .expect("log");
    store
        .log_recommendations(alice(), &[accepted.clone(), shown(30, T0 + 30)])
        .await
        .expect("log");
    store.log_recommendations(alice(), &[]).await.expect("log");
    store
        .log_recommendations(bob(), &[shown(99, T0 + 25)])
        .await
        .expect("log");

    // Newest first; entries of the same second keep the order they were logged in.
    assert_eq!(
        store.recommendations_since(alice(), 0).await.expect("log"),
        [
            shown(30, T0 + 30),
            dismissed.clone(),
            accepted.clone(),
            shown(10, T0 + 10)
        ]
    );
    // `since` is inclusive.
    assert_eq!(
        store
            .recommendations_since(alice(), T0 + 20)
            .await
            .expect("log"),
        [shown(30, T0 + 30), dismissed, accepted]
    );
    assert!(
        store
            .recommendations_since(alice(), T0 + 31)
            .await
            .expect("log")
            .is_empty()
    );
    assert_eq!(
        store.recommendations_since(bob(), 0).await.expect("log"),
        [shown(99, T0 + 25)]
    );

    // The same game may be logged repeatedly.
    store
        .log_recommendations(bob(), &[shown(99, T0 + 25)])
        .await
        .expect("log");
    assert_eq!(
        store
            .recommendations_since(bob(), 0)
            .await
            .expect("log")
            .len(),
        2
    );
}

fn until(mut new: NewMemory, expires_at: i64) -> NewMemory {
    new.expires_at = Some(expires_at);
    new
}

async fn active(store: &dyn MemoryStore) -> Vec<Memory> {
    store
        .list(alice(), &MemoryFilter::default())
        .await
        .expect("list")
}

async fn a_lasting_memory_replaces_a_lasting_one(store: &dyn MemoryStore, clock: &FixedClock) {
    let old = store
        .save(alice(), with_rule("at most 20", budget_rule(2_000)))
        .await
        .expect("save")
        .memory;
    clock.advance(5);
    let new = store
        .save(alice(), with_rule("at most 40", budget_rule(4_000)))
        .await
        .expect("save");
    assert_eq!(new.replaced, Some(old));
    assert_eq!(list_all(store).await, [new.memory]);
}

/// "No more than 10 this week" must not erase "never more than 20": the
/// weekly rule is stored next to the lasting one, and the lasting one
/// counts again once the week is over.
async fn a_temporary_memory_shadows_a_lasting_one_and_never_removes_it(
    store: &dyn MemoryStore,
    clock: &FixedClock,
) {
    let lasting = store
        .save(alice(), with_rule("never more than 20", budget_rule(2_000)))
        .await
        .expect("save")
        .memory;
    clock.advance(5);
    let weekly = store
        .save(
            alice(),
            until(with_rule("10 this week", budget_rule(1_000)), T0 + 1_000),
        )
        .await
        .expect("save");
    assert_eq!(weekly.replaced, None, "nothing was removed");
    assert_eq!(weekly.memory.created_at, T0 + 5);

    // Both are stored; the temporary one is listed first while it is live.
    assert_eq!(
        active(store).await,
        [weekly.memory.clone(), lasting.clone()]
    );
    assert_eq!(
        store.get(alice(), &lasting.id).await.expect("get"),
        Some(lasting.clone())
    );

    // After the week the lasting rule is the only one that counts.
    clock.set(T0 + 1_000);
    assert_eq!(active(store).await, std::slice::from_ref(&lasting));
    assert_eq!(list_all(store).await.len(), 2);

    // A second temporary rule after the first has lapsed replaces the
    // lapsed one, still without touching the lasting rule.
    let next = store
        .save(
            alice(),
            until(with_rule("15 this week", budget_rule(1_500)), T0 + 2_000),
        )
        .await
        .expect("save");
    assert_eq!(next.replaced, Some(weekly.memory));
    assert_eq!(active(store).await, [next.memory, lasting]);
}

async fn a_lasting_memory_replaces_lasting_and_temporary_ones(
    store: &dyn MemoryStore,
    clock: &FixedClock,
) {
    let lasting = store
        .save(alice(), taste("Horror", Sentiment::Avoid))
        .await
        .expect("save")
        .memory;
    clock.advance(5);
    store
        .save(alice(), until(taste("horror", Sentiment::Like), T0 + 1_000))
        .await
        .expect("save");
    store
        .save(alice(), taste("Puzzle", Sentiment::Love))
        .await
        .expect("save");
    assert_eq!(list_all(store).await.len(), 3);

    clock.advance(5);
    let settled = store
        .save(alice(), taste("Horror", Sentiment::Love))
        .await
        .expect("save");
    // Both older memories on the subject are gone; the lasting one is the
    // one reported, and its creation time is kept.
    assert_eq!(settled.replaced, Some(lasting));
    assert_eq!(settled.memory.created_at, T0);
    let all = list_all(store).await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], settled.memory);

    // With only a temporary memory on the subject, that one is replaced.
    let passing = store
        .save(alice(), until(taste("Racing", Sentiment::Like), T0 + 1_000))
        .await
        .expect("save")
        .memory;
    let lasting = store
        .save(alice(), taste("Racing", Sentiment::Dislike))
        .await
        .expect("save");
    assert_eq!(lasting.replaced, Some(passing));
    assert_eq!(lasting.memory.expires_at, None);
    assert_eq!(list_all(store).await.len(), 3);
}

async fn a_temporary_memory_replaces_only_temporary_ones_it_outlasts(
    store: &dyn MemoryStore,
    clock: &FixedClock,
) {
    let week = store
        .save(
            alice(),
            until(with_rule("10 this week", budget_rule(1_000)), T0 + 700),
        )
        .await
        .expect("save")
        .memory;

    // The same subject for longer: the shorter rule is replaced.
    clock.advance(5);
    let month = store
        .save(
            alice(),
            until(with_rule("30 this month", budget_rule(3_000)), T0 + 3_000),
        )
        .await
        .expect("save");
    assert_eq!(month.replaced, Some(week));
    assert_eq!(month.memory.created_at, T0);
    assert_eq!(list_all(store).await, std::slice::from_ref(&month.memory));

    // A rule that ends sooner is stored next to the longer one, which
    // counts again afterwards.
    clock.advance(5);
    let weekend = store
        .save(
            alice(),
            until(with_rule("5 this weekend", budget_rule(500)), T0 + 200),
        )
        .await
        .expect("save");
    assert_eq!(weekend.replaced, None);
    assert_eq!(
        active(store).await,
        [weekend.memory.clone(), month.memory.clone()]
    );
    clock.set(T0 + 200);
    assert_eq!(active(store).await, std::slice::from_ref(&month.memory));

    // The same expiry replaces.
    let same = store
        .save(
            alice(),
            until(with_rule("25 this month", budget_rule(2_500)), T0 + 3_000),
        )
        .await
        .expect("save");
    assert_eq!(same.replaced, Some(month.memory));
    // The lapsed weekend rule went with it: it expires no later.
    assert_eq!(list_all(store).await, [same.memory]);
}

async fn temporary_notes_shadow_lasting_notes(store: &dyn MemoryStore, clock: &FixedClock) {
    let lasting = store
        .save(alice(), note("I play on the couch"))
        .await
        .expect("save")
        .memory;
    clock.advance(5);
    let passing = store
        .save(alice(), until(note("i play on the COUCH"), T0 + 100))
        .await
        .expect("save");
    assert_eq!(passing.replaced, None);
    assert_eq!(list_all(store).await.len(), 2);

    clock.set(T0 + 100);
    assert_eq!(active(store).await, std::slice::from_ref(&lasting));

    let again = store
        .save(alice(), note("I PLAY ON THE COUCH"))
        .await
        .expect("save");
    assert_eq!(again.replaced, Some(lasting));
    assert_eq!(list_all(store).await, [again.memory]);
}

async fn update_may_not_create_a_second_lasting_memory_on_a_subject(
    store: &dyn MemoryStore,
    clock: &FixedClock,
) {
    let lasting = store
        .save(alice(), with_rule("never more than 20", budget_rule(2_000)))
        .await
        .expect("save")
        .memory;
    let weekly = store
        .save(
            alice(),
            until(with_rule("10 this week", budget_rule(1_000)), T0 + 1_000),
        )
        .await
        .expect("save")
        .memory;
    clock.advance(5);

    // Renewing or changing the temporary rule is fine: it stays temporary.
    let renewed = store
        .update(
            alice(),
            &weekly.id,
            MemoryPatch {
                text: Some("12 this week".to_owned()),
                rule: Some(Some(budget_rule(1_200))),
                expires_at: Some(Some(T0 + 2_000)),
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(renewed.expires_at, Some(T0 + 2_000));

    // Making it lasting would leave two lasting rules on one subject.
    assert_invalid_input(
        store
            .update(
                alice(),
                &weekly.id,
                MemoryPatch {
                    expires_at: Some(None),
                    ..MemoryPatch::default()
                },
            )
            .await,
    );
    // So would pointing another lasting memory at the subject.
    let other = store
        .save(alice(), taste("Horror", Sentiment::Avoid))
        .await
        .expect("save")
        .memory;
    assert_invalid_input(
        store
            .update(
                alice(),
                &other.id,
                MemoryPatch {
                    rule: Some(Some(budget_rule(5_000))),
                    ..MemoryPatch::default()
                },
            )
            .await,
    );
    // A temporary memory may move onto a subject that has a lasting one.
    let moved = store
        .update(
            alice(),
            &other.id,
            MemoryPatch {
                rule: Some(Some(budget_rule(5_000))),
                expires_at: Some(Some(T0 + 500)),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(moved.rule, Some(budget_rule(5_000)));

    // The lasting rule may itself become temporary, and then the other
    // may become lasting.
    store
        .update(
            alice(),
            &lasting.id,
            MemoryPatch {
                expires_at: Some(Some(T0 + 50)),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    let promoted = store
        .update(
            alice(),
            &weekly.id,
            MemoryPatch {
                expires_at: Some(None),
                ..MemoryPatch::default()
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(promoted.expires_at, None);
    assert_eq!(list_all(store).await.len(), 3);
}

/// Memories past their expiry stay for a while so that they can be shown
/// and renewed, but they must not lock a user out of saving new ones.
async fn lapsed_memories_do_not_count_toward_the_limit(
    store: &dyn MemoryStore,
    clock: &FixedClock,
) {
    let kept = store
        .save(alice(), note("lasting"))
        .await
        .expect("save")
        .memory;
    for i in 0..MAX_MEMORIES_PER_USER - 1 {
        store
            .save(alice(), until(note(&format!("this week {i}")), T0 + 100))
            .await
            .expect("save below the limit");
    }
    // Full while they are live.
    assert_invalid_input(store.save(alice(), note("one too many")).await);
    assert_eq!(list_all(store).await.len(), MAX_MEMORIES_PER_USER);

    clock.set(T0 + 100);
    assert_eq!(active(store).await, std::slice::from_ref(&kept));
    let saved = store
        .save(alice(), note("after the week"))
        .await
        .expect("lapsed memories do not block a save")
        .memory;
    // The lapsed ones made room rather than piling up beyond the limit.
    let all = list_all(store).await;
    assert!(all.len() <= MAX_MEMORIES_PER_USER, "{}", all.len());
    assert_eq!(active(store).await, [saved, kept]);

    // The limit still holds for memories that count.
    for i in 0..MAX_MEMORIES_PER_USER - 2 {
        store
            .save(alice(), note(&format!("lasting {i}")))
            .await
            .expect("save below the limit");
    }
    assert_invalid_input(store.save(alice(), note("one too many")).await);
    assert_eq!(list_all(store).await.len(), MAX_MEMORIES_PER_USER);
    // Another user is not affected by any of this.
    store.save(bob(), note("mine")).await.expect("other user");
}
