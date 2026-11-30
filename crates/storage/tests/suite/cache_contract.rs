//! Behaviour every `KeyValueCache` must have, run against SQLite and
//! against the in-memory reference cache.

use std::sync::Arc;

use steam_mcp_core::ports::{CacheEntry, KeyValueCache};
use steam_mcp_core::testing::{FixedClock, InMemoryCache};
use steam_mcp_storage::SqliteCache;

use crate::support::{T0, clock, in_memory_db, run_against_both};

struct Fixture {
    clock: Arc<FixedClock>,
    store: Box<dyn KeyValueCache>,
}

impl Fixture {
    async fn sqlite() -> Self {
        let clock = clock();
        let store = Box::new(SqliteCache::new(in_memory_db(&clock).await));
        Fixture { clock, store }
    }

    fn reference() -> Self {
        let clock = clock();
        let store = Box::new(InMemoryCache::new(clock.clone()));
        Fixture { clock, store }
    }
}

run_against_both!(Fixture:
    put_then_get_round_trips_with_timestamps,
    put_overwrites_value_and_timestamps,
    namespaces_are_separate,
    expired_entries_are_still_served,
    get_many_answers_in_request_order_and_skips_misses,
    batches_larger_than_one_query_work,
    put_many_overwrites_and_shares_one_expiry,
    purge_removes_only_entries_past_the_grace_period,
    awkward_keys_and_values_are_stored_literally,
    huge_ttl_saturates_instead_of_overflowing,
);

fn keys(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn entry(value: &str, stored_at: i64, expires_at: i64) -> CacheEntry {
    CacheEntry {
        value: value.to_owned(),
        stored_at,
        expires_at,
    }
}

async fn put_then_get_round_trips_with_timestamps(cache: &dyn KeyValueCache, _clock: &FixedClock) {
    assert_eq!(cache.get("app", "620").await.expect("get"), None);
    cache
        .put("app", "620", r#"{"name":"Portal 2"}"#, 3_600)
        .await
        .expect("put");
    assert_eq!(
        cache.get("app", "620").await.expect("get"),
        Some(entry(r#"{"name":"Portal 2"}"#, T0, T0 + 3_600))
    );
    assert_eq!(cache.get("app", "621").await.expect("get"), None);
}

async fn put_overwrites_value_and_timestamps(cache: &dyn KeyValueCache, clock: &FixedClock) {
    cache.put("app", "620", "old", 100).await.expect("put");
    clock.advance(50);
    cache.put("app", "620", "new", 10).await.expect("put");
    assert_eq!(
        cache.get("app", "620").await.expect("get"),
        Some(entry("new", T0 + 50, T0 + 60))
    );
}

async fn namespaces_are_separate(cache: &dyn KeyValueCache, _clock: &FixedClock) {
    cache.put("app", "620", "an app", 100).await.expect("put");
    cache
        .put("tags", "620", "some tags", 100)
        .await
        .expect("put");

    let value = |namespace: &'static str| async move {
        cache
            .get(namespace, "620")
            .await
            .expect("get")
            .map(|e| e.value)
    };
    assert_eq!(value("app").await.as_deref(), Some("an app"));
    assert_eq!(value("tags").await.as_deref(), Some("some tags"));
    assert_eq!(value("prices").await, None);

    let found = cache
        .get_many("tags", &keys(&["620"]))
        .await
        .expect("get many");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1.value, "some tags");
}

async fn expired_entries_are_still_served(cache: &dyn KeyValueCache, clock: &FixedClock) {
    cache.put("app", "620", "stale", 60).await.expect("put");
    clock.advance(59);
    let fresh = cache.get("app", "620").await.expect("get").expect("entry");
    assert!(fresh.is_fresh(T0 + 59));

    // Past its expiry the entry is still there, for when the upstream is
    // down; the caller sees that it is stale.
    clock.advance(10_000);
    let stale = cache.get("app", "620").await.expect("get").expect("entry");
    assert_eq!(stale, entry("stale", T0, T0 + 60));
    assert!(!stale.is_fresh(T0 + 60));
    let many = cache
        .get_many("app", &keys(&["620"]))
        .await
        .expect("get many");
    assert_eq!(many, [("620".to_owned(), stale)]);
}

async fn get_many_answers_in_request_order_and_skips_misses(
    cache: &dyn KeyValueCache,
    _clock: &FixedClock,
) {
    for key in ["a", "b", "c"] {
        cache
            .put("app", key, &format!("value {key}"), 100)
            .await
            .expect("put");
    }
    cache
        .put("other", "d", "elsewhere", 100)
        .await
        .expect("put");

    let found = cache
        .get_many("app", &keys(&["c", "missing", "a", "d", "c"]))
        .await
        .expect("get many");
    let summary: Vec<(&str, &str)> = found
        .iter()
        .map(|(key, entry)| (key.as_str(), entry.value.as_str()))
        .collect();
    assert_eq!(
        summary,
        [("c", "value c"), ("a", "value a"), ("c", "value c")]
    );

    assert!(
        cache
            .get_many("app", &[])
            .await
            .expect("get many")
            .is_empty()
    );
    assert!(
        cache
            .get_many("app", &keys(&["x", "y"]))
            .await
            .expect("get many")
            .is_empty()
    );
}

async fn batches_larger_than_one_query_work(cache: &dyn KeyValueCache, _clock: &FixedClock) {
    // More keys than any SQLite build accepts as parameters of a single
    // statement (the limit is 32,766 at most), and not a multiple of the
    // SQLite store's chunk size.
    let entries: Vec<(String, String)> = (0..33_203)
        .map(|i| (format!("key-{i}"), format!("value-{i}")))
        .collect();
    cache
        .put_many("app", &entries, 600)
        .await
        .expect("put many");

    // Ask for every stored key in reverse, interleaved with misses.
    let mut wanted = Vec::new();
    for (key, _) in entries.iter().rev() {
        wanted.push(key.clone());
        wanted.push(format!("{key}-missing"));
    }
    let found = cache.get_many("app", &wanted).await.expect("get many");

    assert_eq!(found.len(), entries.len());
    for ((key, entry), (expected_key, expected_value)) in found.iter().zip(entries.iter().rev()) {
        assert_eq!(key, expected_key);
        assert_eq!(entry.value, *expected_value);
        assert_eq!(entry.expires_at, T0 + 600);
    }
}

async fn put_many_overwrites_and_shares_one_expiry(cache: &dyn KeyValueCache, clock: &FixedClock) {
    cache.put("app", "a", "old a", 10).await.expect("put");
    cache.put("app", "keep", "kept", 10).await.expect("put");
    clock.advance(5);

    let batch = vec![
        ("a".to_owned(), "new a".to_owned()),
        ("b".to_owned(), "new b".to_owned()),
        // The same key twice in one batch: the last value wins.
        ("b".to_owned(), "newest b".to_owned()),
    ];
    cache.put_many("app", &batch, 100).await.expect("put many");
    cache.put_many("app", &[], 100).await.expect("empty batch");

    assert_eq!(
        cache.get("app", "a").await.expect("get"),
        Some(entry("new a", T0 + 5, T0 + 105))
    );
    assert_eq!(
        cache.get("app", "b").await.expect("get"),
        Some(entry("newest b", T0 + 5, T0 + 105))
    );
    assert_eq!(
        cache.get("app", "keep").await.expect("get"),
        Some(entry("kept", T0, T0 + 10))
    );
}

async fn purge_removes_only_entries_past_the_grace_period(
    cache: &dyn KeyValueCache,
    clock: &FixedClock,
) {
    cache.put("app", "long gone", "x", 10).await.expect("put");
    cache.put("app", "boundary", "x", 40).await.expect("put");
    cache.put("app", "in grace", "x", 41).await.expect("put");
    cache.put("tags", "fresh", "x", 1_000).await.expect("put");

    // Nothing has expired for long enough yet.
    clock.set(T0 + 50);
    assert_eq!(cache.purge_expired(60).await.expect("purge"), 0);

    // Now + 100 with 60 seconds of grace: everything that expired at or
    // before T0 + 40 goes.
    clock.set(T0 + 100);
    assert_eq!(cache.purge_expired(60).await.expect("purge"), 2);
    assert_eq!(cache.get("app", "long gone").await.expect("get"), None);
    assert_eq!(cache.get("app", "boundary").await.expect("get"), None);
    assert!(cache.get("app", "in grace").await.expect("get").is_some());
    assert!(cache.get("tags", "fresh").await.expect("get").is_some());

    assert_eq!(cache.purge_expired(60).await.expect("purge"), 0);
    assert_eq!(cache.purge_expired(0).await.expect("purge"), 1);
    assert!(cache.get("tags", "fresh").await.expect("get").is_some());
}

async fn awkward_keys_and_values_are_stored_literally(
    cache: &dyn KeyValueCache,
    _clock: &FixedClock,
) {
    let cases = [
        ("", "empty key"),
        ("100%", "percent"),
        ("a_b", "underscore"),
        ("it's", "quote"),
        ("'; DROP TABLE cache; --", "injection"),
        ("ключ 🎮", "unicode"),
        (
            "?1",
            r#"{"text":"quotes \" and 'single' and \\ and 日本語"}"#,
        ),
    ];
    for (key, value) in cases {
        cache.put("odd ' ns %", key, value, 100).await.expect("put");
    }
    for (key, value) in cases {
        let found = cache.get("odd ' ns %", key).await.expect("get");
        assert_eq!(
            found.map(|e| e.value).as_deref(),
            Some(value),
            "key {key:?}"
        );
    }
    // `%` and `_` in a key are not patterns.
    assert_eq!(cache.get("odd ' ns %", "a%").await.expect("get"), None);
    assert_eq!(cache.get("odd ' ns %", "aXb").await.expect("get"), None);

    let all_keys: Vec<String> = cases.iter().map(|(key, _)| (*key).to_owned()).collect();
    let found = cache
        .get_many("odd ' ns %", &all_keys)
        .await
        .expect("get many");
    assert_eq!(found.len(), cases.len());
    for ((key, entry), (expected_key, expected_value)) in found.iter().zip(cases) {
        assert_eq!(key, expected_key);
        assert_eq!(entry.value, expected_value);
    }
}

async fn huge_ttl_saturates_instead_of_overflowing(cache: &dyn KeyValueCache, _clock: &FixedClock) {
    cache
        .put("app", "forever", "x", u64::MAX)
        .await
        .expect("put");
    cache
        .put_many("app", &[("also".to_owned(), "y".to_owned())], u64::MAX)
        .await
        .expect("put many");
    for key in ["forever", "also"] {
        let found = cache.get("app", key).await.expect("get").expect("entry");
        assert_eq!(found.expires_at, i64::MAX);
    }
    // A grace period beyond the beginning of time removes nothing.
    assert_eq!(cache.purge_expired(u64::MAX).await.expect("purge"), 0);
}
