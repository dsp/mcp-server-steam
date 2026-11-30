//! Behaviour every `AuthStore` must have, run against SQLite and against
//! the in-memory store.

use std::sync::Arc;
use std::time::Duration;

use steam_mcp_core::ports::Clock;
use steam_mcp_core::testing::FixedClock;
use steam_mcp_core::{Error, SteamId};
use steam_mcp_storage::{
    AuthPurge, AuthStore, AuthorizationCode, CLIENT_EVICTION_GRACE_SECONDS,
    CLIENT_IDLE_EVICTION_SECONDS, CLIENT_REGISTRATION_SERVICE, ClientRegistration, CodeRedemption,
    DEFAULT_MAX_OAUTH_CLIENTS, InMemoryAuthStore, MAX_CLIENT_ID_BYTES, MAX_CLIENT_NAME_BYTES,
    MAX_CODE_CHALLENGE_BYTES, MAX_CSRF_SECRET_BYTES, MAX_ID_BYTES, MAX_REDIRECT_URI_BYTES,
    MAX_REDIRECT_URIS, MAX_RESOURCE_BYTES, MAX_SCOPE_BYTES, MAX_STATE_BYTES, NewAuthorizationCode,
    NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient, PendingAuthorization,
    REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome, SecretHash,
    SqliteAuthStore, SuccessorToken, TokenIssue, TokenKind, TokenRecord,
};

use crate::support::{T0, alice, assert_invalid_input, bob, clock, in_memory_db, run_against_both};

/// Small enough to reach in a test.
const MAX_CLIENTS: usize = 3;

struct Fixture {
    clock: Arc<FixedClock>,
    store: Box<dyn AuthStore>,
}

impl Fixture {
    async fn sqlite() -> Self {
        let clock = clock();
        let store = SqliteAuthStore::new(in_memory_db(&clock).await).with_max_clients(MAX_CLIENTS);
        Fixture {
            clock,
            store: Box::new(store),
        }
    }

    fn reference() -> Self {
        let clock = clock();
        let store = InMemoryAuthStore::new(clock.clone()).with_max_clients(MAX_CLIENTS);
        Fixture {
            clock,
            store: Box::new(store),
        }
    }
}

run_against_both!(Fixture:
    clients_register_and_are_found,
    duplicate_client_id_is_rejected_without_evicting,
    stale_never_used_clients_are_evicted_oldest_first,
    used_clients_are_evicted_only_after_a_long_idle_time,
    a_registration_flood_cannot_evict_a_client_that_is_signing_in,
    touched_flood_clients_cannot_evict_a_client_people_use,
    a_client_with_live_grants_is_never_evicted,
    late_unauthenticated_authorizations_do_not_pin_unused_clients,
    a_full_table_refuses_registrations_with_a_retry_hint,
    oversized_records_are_refused,
    records_at_the_size_limits_are_stored,
    pending_authorization_lifecycle,
    pending_authorization_expires,
    the_user_of_a_pending_authorization_is_bound_once,
    expiry_is_final_even_when_the_clock_steps_back,
    code_is_redeemed_exactly_once,
    replayed_code_revokes_tokens_issued_from_it,
    replay_before_tokens_are_stored_blocks_them,
    expired_and_unknown_codes_are_invalid,
    tokens_are_found_only_by_matching_kind_while_valid,
    token_batches_are_all_or_nothing,
    refresh_rotation_spends_the_old_token,
    reusing_a_rotated_refresh_token_revokes_the_family,
    rotation_rejects_tokens_it_must_not_accept,
    failed_rotation_leaves_the_token_usable,
    revoking_a_family_spares_other_families,
    signing_a_user_out_everywhere,
    signing_a_user_out_cancels_their_pending_authorizations,
    a_code_cannot_be_redeemed_twice_even_after_purge,
    rotation_cannot_be_abused_across_clients_kinds_or_revocation,
    deleting_a_user_removes_what_was_issued_to_them,
    nonces_are_accepted_once,
    purge_removes_what_expired_and_reports_counts,
    family_blocks_are_lifted_after_the_retention,
    hostile_strings_are_stored_literally,
);

const CLIENT: &str = "client-1";
const FAMILY: &str = "family-1";
const RESOURCE: &str = "https://steam.example/mcp";

fn new_client(client_id: &str) -> NewOAuthClient {
    NewOAuthClient {
        client_id: client_id.to_owned(),
        client_name: Some(format!("{client_id} app")),
        redirect_uris: vec![
            "https://claude.ai/api/mcp/auth_callback".to_owned(),
            "http://127.0.0.1:33418/callback".to_owned(),
        ],
    }
}

fn pending(id: &str, expires_at: i64) -> NewPendingAuthorization {
    NewPendingAuthorization {
        id: id.to_owned(),
        client_id: CLIENT.to_owned(),
        client_name: "Claude".to_owned(),
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        state: Some("opaque-state".to_owned()),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".to_owned(),
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        csrf_secret: "csrf-secret".to_owned(),
        expires_at,
    }
}

fn code(secret: &str, family_id: &str, user: SteamId, expires_at: i64) -> NewAuthorizationCode {
    NewAuthorizationCode {
        hash: SecretHash::of(secret),
        family_id: family_id.to_owned(),
        client_id: CLIENT.to_owned(),
        steam_id: user,
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        code_challenge: "challenge".to_owned(),
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        expires_at,
    }
}

fn token(
    secret: &str,
    kind: TokenKind,
    family_id: &str,
    user: SteamId,
    expires_at: i64,
) -> NewToken {
    NewToken {
        hash: SecretHash::of(secret),
        kind,
        family_id: family_id.to_owned(),
        client_id: CLIENT.to_owned(),
        steam_id: user,
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        expires_at,
    }
}

/// Stores an access and a refresh token named `<prefix>-access` and
/// `<prefix>-refresh`, valid for one and for thirty days.
async fn issue_pair(store: &dyn AuthStore, prefix: &str, family_id: &str, user: SteamId) {
    let issued = store
        .insert_tokens(vec![
            token(
                &format!("{prefix}-access"),
                TokenKind::Access,
                family_id,
                user,
                T0 + 86_400,
            ),
            token(
                &format!("{prefix}-refresh"),
                TokenKind::Refresh,
                family_id,
                user,
                T0 + 30 * 86_400,
            ),
        ])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::Stored);
}

fn rotation(presented: &str, successor_prefix: &str) -> RefreshRotation {
    RefreshRotation {
        presented: SecretHash::of(presented),
        client_id: CLIENT.to_owned(),
        access: SuccessorToken {
            hash: SecretHash::of(format!("{successor_prefix}-access")),
            expires_at: T0 + 2 * 86_400,
        },
        refresh: SuccessorToken {
            hash: SecretHash::of(format!("{successor_prefix}-refresh")),
            expires_at: T0 + 60 * 86_400,
        },
    }
}

async fn find(store: &dyn AuthStore, secret: &str, kind: TokenKind) -> Option<TokenRecord> {
    store
        .find_token(&SecretHash::of(secret), kind)
        .await
        .expect("find token")
}

async fn usable(store: &dyn AuthStore, secret: &str, kind: TokenKind) -> bool {
    find(store, secret, kind).await.is_some()
}

async fn redeem(store: &dyn AuthStore, secret: &str) -> CodeRedemption {
    store
        .take_code(&SecretHash::of(secret))
        .await
        .expect("take code")
}

async fn client_exists(store: &dyn AuthStore, client_id: &str) -> bool {
    store
        .get_client(client_id)
        .await
        .expect("get client")
        .is_some()
}

async fn clients_register_and_are_found(store: &dyn AuthStore, clock: &FixedClock) {
    assert_eq!(store.get_client("client-1").await.expect("get"), None);
    assert!(!store.touch_client("client-1").await.expect("touch"));

    let registered = store
        .insert_client(new_client("client-1"))
        .await
        .expect("insert");
    let expected = OAuthClient {
        client_id: "client-1".to_owned(),
        client_name: Some("client-1 app".to_owned()),
        redirect_uris: new_client("client-1").redirect_uris,
        created_at: T0,
        last_used_at: None,
    };
    assert_eq!(registered, expected);
    assert_eq!(
        store.get_client("client-1").await.expect("get"),
        Some(expected.clone())
    );

    clock.advance(120);
    assert!(store.touch_client("client-1").await.expect("touch"));
    assert_eq!(
        store.get_client("client-1").await.expect("get"),
        Some(OAuthClient {
            last_used_at: Some(T0 + 120),
            ..expected
        })
    );

    // A client without a name and without redirect URIs is storable too;
    // whether it is acceptable is the server's decision.
    let bare = NewOAuthClient {
        client_id: "bare".to_owned(),
        client_name: None,
        redirect_uris: Vec::new(),
    };
    store.insert_client(bare).await.expect("insert");
    let found = store
        .get_client("bare")
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(found.client_name, None);
    assert!(found.redirect_uris.is_empty());
}

async fn duplicate_client_id_is_rejected_without_evicting(store: &dyn AuthStore, _: &FixedClock) {
    for id in ["a", "b", "c"] {
        store.insert_client(new_client(id)).await.expect("insert");
    }
    // The table is full; a rejected registration must not cost anyone their place.
    assert_invalid_input(store.insert_client(new_client("b")).await);
    for id in ["a", "b", "c"] {
        assert!(client_exists(store, id).await, "client {id}");
    }
}

const GRACE: i64 = CLIENT_EVICTION_GRACE_SECONDS as i64;
const IDLE: i64 = CLIENT_IDLE_EVICTION_SECONDS as i64;

/// Asserts that a registration was refused because the table is full of
/// protected clients, and returns the retry hint.
#[track_caller]
fn assert_refused(outcome: Result<OAuthClient, Error>) -> Duration {
    match outcome {
        Err(Error::RateLimited {
            service,
            retry_after: Some(retry_after),
        }) if service == CLIENT_REGISTRATION_SERVICE => retry_after,
        other => panic!("expected the registration to be refused, got {other:?}"),
    }
}

/// A pending authorization, code or token of a client other than [`CLIENT`].
fn pending_for(client_id: &str, id: &str, expires_at: i64) -> NewPendingAuthorization {
    NewPendingAuthorization {
        client_id: client_id.to_owned(),
        ..pending(id, expires_at)
    }
}

fn code_for(client_id: &str, secret: &str, expires_at: i64) -> NewAuthorizationCode {
    NewAuthorizationCode {
        client_id: client_id.to_owned(),
        ..code(secret, &format!("family-{secret}"), alice(), expires_at)
    }
}

fn token_for(client_id: &str, secret: &str, kind: TokenKind, expires_at: i64) -> NewToken {
    NewToken {
        client_id: client_id.to_owned(),
        ..token(
            secret,
            kind,
            &format!("family-{secret}"),
            alice(),
            expires_at,
        )
    }
}

async fn stale_never_used_clients_are_evicted_oldest_first(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    store
        .insert_client(new_client("used"))
        .await
        .expect("insert");
    assert!(store.touch_client("used").await.expect("touch"));
    clock.advance(10);
    // Two never-used clients registered in the same second.
    store
        .insert_client(new_client("idle-1"))
        .await
        .expect("insert");
    store
        .insert_client(new_client("idle-2"))
        .await
        .expect("insert");

    // Once they are past the grace period, each new registration displaces
    // the oldest client nobody ever used, even though "used" is older and
    // was last active before they registered.
    clock.advance(GRACE);
    store
        .insert_client(new_client("new-1"))
        .await
        .expect("insert");
    assert!(!client_exists(store, "idle-1").await);
    assert!(client_exists(store, "idle-2").await);

    store
        .insert_client(new_client("new-2"))
        .await
        .expect("insert");
    assert!(!client_exists(store, "idle-2").await);

    // A flood only ever churns through its own stale registrations.
    for i in 0..20 {
        clock.advance(GRACE);
        store
            .insert_client(new_client(&format!("flood-{i}")))
            .await
            .expect("insert");
    }
    assert!(client_exists(store, "used").await);
    assert!(client_exists(store, "flood-19").await);
    assert!(client_exists(store, "flood-18").await);
    assert!(!client_exists(store, "flood-17").await);
}

async fn used_clients_are_evicted_only_after_a_long_idle_time(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    for id in ["a", "b", "c"] {
        store.insert_client(new_client(id)).await.expect("insert");
        clock.advance(10);
    }
    // Use them in the order b, c, a: "b" is now the least recently used.
    for id in ["b", "c", "a"] {
        assert!(store.touch_client(id).await.expect("touch"));
        clock.advance(10);
    }

    // Past the grace period but used recently: none of them may go.
    clock.advance(GRACE);
    assert_refused(store.insert_client(new_client("d")).await);
    for id in ["a", "b", "c"] {
        assert!(client_exists(store, id).await, "client {id}");
    }

    // A month without use, and holding nothing live, makes them evictable,
    // least recently used first.
    clock.advance(IDLE);
    store.insert_client(new_client("d")).await.expect("insert");
    assert!(!client_exists(store, "b").await);
    for id in ["a", "c", "d"] {
        assert!(client_exists(store, id).await, "client {id}");
    }

    // "d" is within its grace period, so "c" is the next to go.
    store.insert_client(new_client("e")).await.expect("insert");
    assert!(!client_exists(store, "c").await);
    assert!(client_exists(store, "d").await);

    // Once "d" and "e" are stale, they go before "a", which was used.
    clock.advance(GRACE);
    store.insert_client(new_client("f")).await.expect("insert");
    assert!(!client_exists(store, "d").await);
    assert!(client_exists(store, "a").await);
    assert!(client_exists(store, "e").await);
}

/// Dynamic Client Registration is unauthenticated. A client that has just
/// registered and whose user is still at the Steam login page has never
/// been "used"; a flood of registrations must not be able to delete it.
async fn a_registration_flood_cannot_evict_a_client_that_is_signing_in(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    store
        .insert_client(new_client("victim"))
        .await
        .expect("register");

    // The flood arrives while the victim's user is at Steam.
    let mut refused = 0;
    for n in 0..50 {
        if store
            .insert_client(new_client(&format!("flood-a-{n}")))
            .await
            .is_err()
        {
            refused += 1;
        }
    }
    assert_eq!(refused, 50 - (MAX_CLIENTS - 1), "the table holds no more");
    assert!(client_exists(store, "victim").await);

    // The victim's browser reaches /authorize, which parks a transaction.
    store
        .put_transaction(pending_for("victim", "tx-victim", T0 + 2 * GRACE))
        .await
        .expect("park");

    // Later waves displace the flood's own stale entries, never the victim.
    for wave in 0..3 {
        clock.advance(GRACE / 2 + 1);
        for n in 0..50 {
            let _ = store
                .insert_client(new_client(&format!("flood-b-{wave}-{n}")))
                .await;
        }
        assert!(client_exists(store, "victim").await, "wave {wave}");
    }
}

/// An attacker who also "uses" what it registers must not outrank a real
/// client that was used earlier.
async fn touched_flood_clients_cannot_evict_a_client_people_use(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    store
        .insert_client(new_client("victim"))
        .await
        .expect("register");
    assert!(store.touch_client("victim").await.expect("touch"));
    for wave in 0..5 {
        clock.advance(if wave == 0 { 60 } else { GRACE });
        for n in 0..3 {
            let id = format!("attacker-{wave}-{n}");
            if store.insert_client(new_client(&id)).await.is_ok() {
                assert!(store.touch_client(&id).await.expect("touch"));
            }
        }
        assert!(client_exists(store, "victim").await, "wave {wave}");
    }
}

async fn a_client_with_live_grants_is_never_evicted(store: &dyn AuthStore, clock: &FixedClock) {
    let far = T0 + 10 * IDLE;
    for id in ["with-transaction", "with-code", "with-token"] {
        store.insert_client(new_client(id)).await.expect("register");
    }
    store
        .put_transaction(pending_for("with-transaction", "tx", far))
        .await
        .expect("park");
    store
        .put_code(code_for("with-code", "the-code", far))
        .await
        .expect("put code");
    let issued = store
        .insert_tokens(vec![token_for(
            "with-token",
            "the-refresh",
            TokenKind::Refresh,
            far,
        )])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::Stored);

    // Never touched and long past every time limit, yet all three hold
    // something a user could still act on.
    clock.advance(2 * IDLE);
    assert_refused(store.insert_client(new_client("newcomer")).await);

    // Each grant that ends frees its client for eviction.
    assert!(store.take_transaction("tx").await.expect("take").is_some());
    store
        .insert_client(new_client("newcomer-1"))
        .await
        .expect("register");
    assert!(!client_exists(store, "with-transaction").await);

    assert!(matches!(
        redeem(store, "the-code").await,
        CodeRedemption::Redeemed(_)
    ));
    clock.advance(GRACE);
    store
        .insert_client(new_client("newcomer-2"))
        .await
        .expect("register");
    assert!(!client_exists(store, "with-code").await);
    assert!(client_exists(store, "with-token").await);

    store
        .revoke_family("family-the-refresh")
        .await
        .expect("revoke");
    clock.advance(GRACE);
    store
        .insert_client(new_client("newcomer-3"))
        .await
        .expect("register");
    assert!(!client_exists(store, "with-token").await);
}

async fn a_full_table_refuses_registrations_with_a_retry_hint(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    for id in ["a", "b", "c"] {
        store.insert_client(new_client(id)).await.expect("register");
        clock.advance(100);
    }
    // "a" leaves its grace period first, 300 seconds after it registered.
    let retry_after = assert_refused(store.insert_client(new_client("d")).await);
    assert_eq!(retry_after, Duration::from_secs(GRACE as u64 - 300));
    // A refusal changes nothing.
    for id in ["a", "b", "c"] {
        assert!(client_exists(store, id).await, "client {id}");
    }
    assert!(!client_exists(store, "d").await);

    // The same outcome as a value.
    assert_eq!(
        store
            .register_client(new_client("d"))
            .await
            .expect("register"),
        ClientRegistration::AtCapacity { retry_after }
    );

    // After the hinted wait the registration goes through.
    clock.advance(retry_after.as_secs() as i64);
    let registered = store
        .register_client(new_client("d"))
        .await
        .expect("register");
    assert!(
        matches!(registered, ClientRegistration::Registered(client) if client.client_id == "d")
    );
    assert!(!client_exists(store, "a").await);
}

async fn oversized_records_are_refused(store: &dyn AuthStore, _: &FixedClock) {
    let over = |limit: usize| "x".repeat(limit + 1);

    // A registration with a megabyte of name and a megabyte
    // of redirect URIs.
    let huge = NewOAuthClient {
        client_id: "big".to_owned(),
        client_name: Some("n".repeat(1024 * 1024)),
        redirect_uris: (0..1_000)
            .map(|n| format!("https://c.example/{n}/{}", "p".repeat(1_000)))
            .collect(),
    };
    assert_invalid_input(store.insert_client(huge).await);

    let clients = [
        NewOAuthClient {
            client_id: over(MAX_ID_BYTES),
            ..new_client("x")
        },
        NewOAuthClient {
            client_name: Some(over(MAX_CLIENT_NAME_BYTES)),
            ..new_client("x")
        },
        NewOAuthClient {
            redirect_uris: vec![over(MAX_REDIRECT_URI_BYTES)],
            ..new_client("x")
        },
        NewOAuthClient {
            redirect_uris: vec!["https://c.example/cb".to_owned(); MAX_REDIRECT_URIS + 1],
            ..new_client("x")
        },
    ];
    for client in clients {
        assert_invalid_input(store.insert_client(client).await);
    }
    assert!(!client_exists(store, "x").await);
    assert!(!client_exists(store, "big").await);

    let base = || pending("tx", T0 + 600);
    let transactions = [
        NewPendingAuthorization {
            id: over(MAX_ID_BYTES),
            ..base()
        },
        NewPendingAuthorization {
            client_id: over(MAX_CLIENT_ID_BYTES),
            ..base()
        },
        NewPendingAuthorization {
            client_name: over(MAX_CLIENT_NAME_BYTES),
            ..base()
        },
        NewPendingAuthorization {
            redirect_uri: over(MAX_REDIRECT_URI_BYTES),
            ..base()
        },
        NewPendingAuthorization {
            state: Some(over(MAX_STATE_BYTES)),
            ..base()
        },
        NewPendingAuthorization {
            code_challenge: over(MAX_CODE_CHALLENGE_BYTES),
            ..base()
        },
        NewPendingAuthorization {
            scope: over(MAX_SCOPE_BYTES),
            ..base()
        },
        NewPendingAuthorization {
            resource: Some(over(MAX_RESOURCE_BYTES)),
            ..base()
        },
        NewPendingAuthorization {
            csrf_secret: over(MAX_CSRF_SECRET_BYTES),
            ..base()
        },
    ];
    for transaction in transactions {
        assert_invalid_input(store.put_transaction(transaction).await);
    }
    assert_eq!(store.get_transaction("tx").await.expect("get"), None);

    let base = || code("the-code", FAMILY, alice(), T0 + 60);
    let codes = [
        NewAuthorizationCode {
            family_id: over(MAX_ID_BYTES),
            ..base()
        },
        NewAuthorizationCode {
            client_id: over(MAX_CLIENT_ID_BYTES),
            ..base()
        },
        NewAuthorizationCode {
            redirect_uri: over(MAX_REDIRECT_URI_BYTES),
            ..base()
        },
        NewAuthorizationCode {
            code_challenge: over(MAX_CODE_CHALLENGE_BYTES),
            ..base()
        },
        NewAuthorizationCode {
            scope: over(MAX_SCOPE_BYTES),
            ..base()
        },
        NewAuthorizationCode {
            resource: Some(over(MAX_RESOURCE_BYTES)),
            ..base()
        },
    ];
    for code in codes {
        assert_invalid_input(store.put_code(code).await);
    }
    assert_eq!(redeem(store, "the-code").await, CodeRedemption::Invalid);

    let base = || token("the-token", TokenKind::Access, FAMILY, alice(), T0 + 60);
    let tokens = [
        NewToken {
            family_id: over(MAX_ID_BYTES),
            ..base()
        },
        NewToken {
            client_id: over(MAX_CLIENT_ID_BYTES),
            ..base()
        },
        NewToken {
            scope: over(MAX_SCOPE_BYTES),
            ..base()
        },
        NewToken {
            resource: Some(over(MAX_RESOURCE_BYTES)),
            ..base()
        },
    ];
    for oversized in tokens {
        // One bad token refuses the whole batch.
        let batch = vec![
            token("good-token", TokenKind::Access, FAMILY, alice(), T0 + 60),
            oversized,
        ];
        assert_invalid_input(store.insert_tokens(batch).await);
    }
    assert!(!usable(store, "good-token", TokenKind::Access).await);
    assert!(!usable(store, "the-token", TokenKind::Access).await);
}

async fn records_at_the_size_limits_are_stored(store: &dyn AuthStore, _: &FixedClock) {
    let at = |limit: usize| "x".repeat(limit);
    let client = NewOAuthClient {
        client_id: at(MAX_ID_BYTES),
        client_name: Some(at(MAX_CLIENT_NAME_BYTES)),
        redirect_uris: vec![at(MAX_REDIRECT_URI_BYTES); MAX_REDIRECT_URIS],
    };
    store.insert_client(client.clone()).await.expect("register");
    let found = store
        .get_client(&client.client_id)
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(found.redirect_uris, client.redirect_uris);

    let transaction = NewPendingAuthorization {
        id: at(MAX_ID_BYTES),
        client_id: at(MAX_CLIENT_ID_BYTES),
        client_name: at(MAX_CLIENT_NAME_BYTES),
        redirect_uri: at(MAX_REDIRECT_URI_BYTES),
        state: Some(at(MAX_STATE_BYTES)),
        code_challenge: at(MAX_CODE_CHALLENGE_BYTES),
        scope: at(MAX_SCOPE_BYTES),
        resource: Some(at(MAX_RESOURCE_BYTES)),
        csrf_secret: at(MAX_CSRF_SECRET_BYTES),
        expires_at: T0 + 600,
    };
    store.put_transaction(transaction).await.expect("park");
    let found = store
        .take_transaction(&at(MAX_ID_BYTES))
        .await
        .expect("take")
        .expect("exists");
    assert_eq!(found.client_id.len(), MAX_CLIENT_ID_BYTES);
    assert_eq!(found.state, Some(at(MAX_STATE_BYTES)));
}

async fn late_unauthenticated_authorizations_do_not_pin_unused_clients(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    for id in ["stale-1", "stale-2", "stale-3"] {
        store.insert_client(new_client(id)).await.expect("register");
    }
    // Past the initial registration grace window, none of them were ever used.
    clock.advance(GRACE + 1);
    let now = clock.now();
    // Repeated unauthenticated `/authorize` hits (`steam_id = None`) must not
    // protect never-used clients from eviction forever.
    for id in ["stale-1", "stale-2", "stale-3"] {
        store
            .put_transaction(pending_for(id, &format!("tx-{id}"), now + GRACE))
            .await
            .expect("park");
    }
    store
        .insert_client(new_client("legitimate"))
        .await
        .expect("unused clients with only late unauthenticated transactions must be evictable");
    assert!(!client_exists(store, "stale-1").await);
    assert!(client_exists(store, "legitimate").await);
}

async fn pending_authorization_lifecycle(store: &dyn AuthStore, clock: &FixedClock) {
    assert_eq!(store.get_transaction("tx-1").await.expect("get"), None);

    let stored = store
        .put_transaction(pending("tx-1", T0 + 600))
        .await
        .expect("put");
    let expected = PendingAuthorization {
        id: "tx-1".to_owned(),
        client_id: CLIENT.to_owned(),
        client_name: "Claude".to_owned(),
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        state: Some("opaque-state".to_owned()),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".to_owned(),
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        csrf_secret: "csrf-secret".to_owned(),
        steam_id: None,
        created_at: T0,
        expires_at: T0 + 600,
    };
    assert_eq!(stored, expected);
    assert_eq!(
        store.get_transaction("tx-1").await.expect("get"),
        Some(expected.clone())
    );
    assert_invalid_input(store.put_transaction(pending("tx-1", T0 + 900)).await);

    // Steam login finishes a little later.
    clock.advance(30);
    let logged_in = PendingAuthorization {
        steam_id: Some(alice()),
        ..expected
    };
    assert_eq!(
        store
            .set_transaction_user("tx-1", alice())
            .await
            .expect("set user"),
        Some(logged_in.clone())
    );
    assert_eq!(
        store.get_transaction("tx-1").await.expect("get"),
        Some(logged_in.clone())
    );
    assert_eq!(
        store
            .set_transaction_user("unknown", alice())
            .await
            .expect("set user"),
        None
    );

    // Consent takes it; a second consent for the same transaction finds nothing.
    assert_eq!(
        store.take_transaction("tx-1").await.expect("take"),
        Some(logged_in)
    );
    assert_eq!(store.take_transaction("tx-1").await.expect("take"), None);
    assert_eq!(store.get_transaction("tx-1").await.expect("get"), None);
    assert_eq!(
        store
            .set_transaction_user("tx-1", alice())
            .await
            .expect("set user"),
        None,
        "a taken transaction cannot be resurrected"
    );

    // Optional fields may be absent.
    let minimal = NewPendingAuthorization {
        state: None,
        resource: None,
        ..pending("tx-2", T0 + 600)
    };
    store.put_transaction(minimal).await.expect("put");
    let found = store
        .take_transaction("tx-2")
        .await
        .expect("take")
        .expect("exists");
    assert_eq!((found.state, found.resource), (None, None));
}

async fn pending_authorization_expires(store: &dyn AuthStore, clock: &FixedClock) {
    for id in ["tx-get", "tx-set", "tx-take"] {
        store
            .put_transaction(pending(id, T0 + 600))
            .await
            .expect("put");
    }
    clock.set(T0 + 599);
    assert!(
        store
            .get_transaction("tx-get")
            .await
            .expect("get")
            .is_some()
    );

    // At the expiry instant it is gone for every operation.
    clock.set(T0 + 600);
    assert_eq!(store.get_transaction("tx-get").await.expect("get"), None);
    assert_eq!(
        store
            .set_transaction_user("tx-set", alice())
            .await
            .expect("set user"),
        None
    );
    assert_eq!(store.take_transaction("tx-take").await.expect("take"), None);
}

async fn code_is_redeemed_exactly_once(store: &dyn AuthStore, clock: &FixedClock) {
    store
        .put_code(code("the-code", FAMILY, alice(), T0 + 60))
        .await
        .expect("put code");
    assert_invalid_input(
        store
            .put_code(code("the-code", "family-2", bob(), T0 + 60))
            .await,
    );

    clock.advance(59);
    let expected = AuthorizationCode {
        family_id: FAMILY.to_owned(),
        client_id: CLIENT.to_owned(),
        steam_id: alice(),
        redirect_uri: "https://claude.ai/api/mcp/auth_callback".to_owned(),
        code_challenge: "challenge".to_owned(),
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        created_at: T0,
        expires_at: T0 + 60,
    };
    assert_eq!(
        redeem(store, "the-code").await,
        CodeRedemption::Redeemed(expected)
    );

    let replayed = CodeRedemption::Replayed {
        family_id: FAMILY.to_owned(),
    };
    assert_eq!(redeem(store, "the-code").await, replayed);
    // The tombstone keeps answering "replayed", also once the code has
    // expired, for as long as it has not been purged.
    clock.advance(1_000);
    assert_eq!(redeem(store, "the-code").await, replayed);
}

async fn replayed_code_revokes_tokens_issued_from_it(store: &dyn AuthStore, _: &FixedClock) {
    store
        .put_code(code("the-code", FAMILY, alice(), T0 + 60))
        .await
        .expect("put code");
    issue_pair(store, "bystander", "family-other", alice()).await;

    assert!(matches!(
        redeem(store, "the-code").await,
        CodeRedemption::Redeemed(_)
    ));
    issue_pair(store, "first", FAMILY, alice()).await;
    assert!(usable(store, "first-access", TokenKind::Access).await);

    // Somebody presents the same code again.
    assert!(matches!(
        redeem(store, "the-code").await,
        CodeRedemption::Replayed { .. }
    ));
    assert!(!usable(store, "first-access", TokenKind::Access).await);
    assert!(!usable(store, "first-refresh", TokenKind::Refresh).await);
    let outcome = store
        .rotate_refresh_token(rotation("first-refresh", "second"))
        .await
        .expect("rotate");
    assert_eq!(outcome, RotationOutcome::Invalid);

    // Tokens from another authorization of the same user are unaffected.
    assert!(usable(store, "bystander-access", TokenKind::Access).await);
    assert!(usable(store, "bystander-refresh", TokenKind::Refresh).await);
}

async fn replay_before_tokens_are_stored_blocks_them(store: &dyn AuthStore, _: &FixedClock) {
    store
        .put_code(code("the-code", FAMILY, alice(), T0 + 60))
        .await
        .expect("put code");
    assert!(matches!(
        redeem(store, "the-code").await,
        CodeRedemption::Redeemed(_)
    ));
    // The replay arrives while the first request is still on its way to
    // storing the tokens: there is nothing to revoke yet.
    assert!(matches!(
        redeem(store, "the-code").await,
        CodeRedemption::Replayed { .. }
    ));

    let issued = store
        .insert_tokens(vec![
            token("late-access", TokenKind::Access, FAMILY, alice(), T0 + 600),
            token(
                "other-access",
                TokenKind::Access,
                "family-other",
                alice(),
                T0 + 600,
            ),
        ])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::FamilyRevoked);
    assert!(!usable(store, "late-access", TokenKind::Access).await);
    assert!(
        !usable(store, "other-access", TokenKind::Access).await,
        "a refused batch stores none of its tokens"
    );
}

async fn expired_and_unknown_codes_are_invalid(store: &dyn AuthStore, clock: &FixedClock) {
    assert_eq!(redeem(store, "never-issued").await, CodeRedemption::Invalid);

    store
        .put_code(code("slow-code", FAMILY, alice(), T0 + 60))
        .await
        .expect("put code");
    clock.set(T0 + 60);
    assert_eq!(redeem(store, "slow-code").await, CodeRedemption::Invalid);
    // An expired code was never redeemed, so presenting it again is not a
    // replay and revokes nothing.
    assert_eq!(redeem(store, "slow-code").await, CodeRedemption::Invalid);
    issue_pair(store, "unrelated", FAMILY, alice()).await;
    assert!(usable(store, "unrelated-access", TokenKind::Access).await);
}

async fn tokens_are_found_only_by_matching_kind_while_valid(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    clock.advance(7);
    let issued = store
        .insert_tokens(vec![
            token("access", TokenKind::Access, FAMILY, alice(), T0 + 3_600),
            token("refresh", TokenKind::Refresh, FAMILY, alice(), T0 + 86_400),
        ])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::Stored);

    let expected = TokenRecord {
        kind: TokenKind::Access,
        family_id: FAMILY.to_owned(),
        client_id: CLIENT.to_owned(),
        steam_id: alice(),
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        issued_at: T0 + 7,
        expires_at: T0 + 3_600,
    };
    assert_eq!(
        find(store, "access", TokenKind::Access).await,
        Some(expected.clone())
    );
    assert_eq!(
        find(store, "refresh", TokenKind::Refresh).await,
        Some(TokenRecord {
            kind: TokenKind::Refresh,
            expires_at: T0 + 86_400,
            ..expected
        })
    );

    // A refresh token must never authenticate a request, and vice versa.
    assert_eq!(find(store, "refresh", TokenKind::Access).await, None);
    assert_eq!(find(store, "access", TokenKind::Refresh).await, None);
    assert_eq!(find(store, "unknown", TokenKind::Access).await, None);
    // Secrets are compared exactly.
    assert_eq!(find(store, "ACCESS", TokenKind::Access).await, None);

    clock.set(T0 + 3_599);
    assert!(usable(store, "access", TokenKind::Access).await);
    clock.set(T0 + 3_600);
    assert!(!usable(store, "access", TokenKind::Access).await);
    assert!(usable(store, "refresh", TokenKind::Refresh).await);
}

async fn token_batches_are_all_or_nothing(store: &dyn AuthStore, _: &FixedClock) {
    issue_pair(store, "existing", FAMILY, alice()).await;

    // The second token of the batch collides with a stored one.
    assert_invalid_input(
        store
            .insert_tokens(vec![
                token("fresh", TokenKind::Access, "family-2", alice(), T0 + 600),
                token(
                    "existing-refresh",
                    TokenKind::Refresh,
                    "family-2",
                    alice(),
                    T0 + 600,
                ),
            ])
            .await,
    );
    assert!(!usable(store, "fresh", TokenKind::Access).await);

    // So does a batch that contains the same secret twice.
    assert_invalid_input(
        store
            .insert_tokens(vec![
                token("twin", TokenKind::Access, "family-2", alice(), T0 + 600),
                token("twin", TokenKind::Refresh, "family-2", alice(), T0 + 600),
            ])
            .await,
    );
    assert!(!usable(store, "twin", TokenKind::Access).await);
    assert!(!usable(store, "twin", TokenKind::Refresh).await);

    // The stored token was not overwritten by the colliding one.
    let kept = find(store, "existing-refresh", TokenKind::Refresh)
        .await
        .expect("still there");
    assert_eq!(kept.family_id, FAMILY);

    assert_eq!(
        store.insert_tokens(Vec::new()).await.expect("empty batch"),
        TokenIssue::Stored
    );
}

async fn refresh_rotation_spends_the_old_token(store: &dyn AuthStore, clock: &FixedClock) {
    issue_pair(store, "first", FAMILY, alice()).await;
    clock.advance(500);

    let outcome = store
        .rotate_refresh_token(rotation("first-refresh", "second"))
        .await
        .expect("rotate");
    let access = TokenRecord {
        kind: TokenKind::Access,
        family_id: FAMILY.to_owned(),
        client_id: CLIENT.to_owned(),
        steam_id: alice(),
        scope: "steam".to_owned(),
        resource: Some(RESOURCE.to_owned()),
        issued_at: T0 + 500,
        expires_at: T0 + 2 * 86_400,
    };
    assert_eq!(
        outcome,
        RotationOutcome::Rotated {
            access: access.clone()
        }
    );

    assert!(!usable(store, "first-refresh", TokenKind::Refresh).await);
    assert_eq!(
        find(store, "second-access", TokenKind::Access).await,
        Some(access.clone())
    );
    assert_eq!(
        find(store, "second-refresh", TokenKind::Refresh).await,
        Some(TokenRecord {
            kind: TokenKind::Refresh,
            expires_at: T0 + 60 * 86_400,
            ..access
        })
    );
    // The previous access token simply runs out on its own.
    assert!(usable(store, "first-access", TokenKind::Access).await);

    // The chain continues from the successor.
    let outcome = store
        .rotate_refresh_token(rotation("second-refresh", "third"))
        .await
        .expect("rotate");
    assert!(matches!(outcome, RotationOutcome::Rotated { .. }));
    assert!(usable(store, "third-refresh", TokenKind::Refresh).await);
}

async fn reusing_a_rotated_refresh_token_revokes_the_family(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    issue_pair(store, "first", FAMILY, alice()).await;
    issue_pair(store, "bystander", "family-other", alice()).await;
    let outcome = store
        .rotate_refresh_token(rotation("first-refresh", "second"))
        .await
        .expect("rotate");
    assert!(matches!(outcome, RotationOutcome::Rotated { .. }));

    // The spent token shows up again: it leaked, and nobody can tell which
    // holder is legitimate.
    let reused = RotationOutcome::Reused {
        family_id: FAMILY.to_owned(),
    };
    let outcome = store
        .rotate_refresh_token(rotation("first-refresh", "stolen"))
        .await
        .expect("rotate");
    assert_eq!(outcome, reused);

    for (secret, kind) in [
        ("first-access", TokenKind::Access),
        ("second-access", TokenKind::Access),
        ("second-refresh", TokenKind::Refresh),
        ("stolen-access", TokenKind::Access),
        ("stolen-refresh", TokenKind::Refresh),
    ] {
        assert!(!usable(store, secret, kind).await, "{secret}");
    }
    let outcome = store
        .rotate_refresh_token(rotation("second-refresh", "third"))
        .await
        .expect("rotate");
    assert_eq!(outcome, RotationOutcome::Invalid);

    // Reuse is reported regardless of who presents the token or when.
    clock.advance(365 * 86_400);
    let mut by_someone_else = rotation("first-refresh", "again");
    by_someone_else.client_id = "another-client".to_owned();
    let outcome = store
        .rotate_refresh_token(by_someone_else)
        .await
        .expect("rotate");
    assert_eq!(outcome, reused);

    clock.set(T0);
    assert!(usable(store, "bystander-refresh", TokenKind::Refresh).await);
}

async fn rotation_rejects_tokens_it_must_not_accept(store: &dyn AuthStore, clock: &FixedClock) {
    issue_pair(store, "first", FAMILY, alice()).await;

    let rotate = |request: RefreshRotation| async move {
        store.rotate_refresh_token(request).await.expect("rotate")
    };

    assert_eq!(
        rotate(rotation("never-issued", "x")).await,
        RotationOutcome::Invalid
    );
    // An access token is not a refresh token.
    assert_eq!(
        rotate(rotation("first-access", "x")).await,
        RotationOutcome::Invalid
    );
    // A refresh token is bound to the client it was issued to.
    let mut wrong_client = rotation("first-refresh", "x");
    wrong_client.client_id = "another-client".to_owned();
    assert_eq!(rotate(wrong_client).await, RotationOutcome::Invalid);

    // None of these attempts spent the token or stored a successor.
    assert!(usable(store, "first-refresh", TokenKind::Refresh).await);
    assert!(!usable(store, "x-access", TokenKind::Access).await);

    // Expired.
    clock.set(T0 + 30 * 86_400);
    assert_eq!(
        rotate(rotation("first-refresh", "x")).await,
        RotationOutcome::Invalid
    );
    clock.set(T0);

    // Revoked. Only the access token is still usable at this point: the
    // refresh token died when it was found expired, and setting the clock
    // back did not revive it.
    assert_eq!(store.revoke_family(FAMILY).await.expect("revoke"), 1);
    assert_eq!(
        rotate(rotation("first-refresh", "x")).await,
        RotationOutcome::Invalid
    );
    assert!(!usable(store, "x-access", TokenKind::Access).await);
    assert!(!usable(store, "x-refresh", TokenKind::Refresh).await);
}

async fn failed_rotation_leaves_the_token_usable(store: &dyn AuthStore, _: &FixedClock) {
    issue_pair(store, "first", FAMILY, alice()).await;
    issue_pair(store, "taken", "family-other", bob()).await;

    // A successor collides with a token that already exists.
    assert_invalid_input(
        store
            .rotate_refresh_token(rotation("first-refresh", "taken"))
            .await,
    );
    // Both successors would be the same secret.
    let mut twins = rotation("first-refresh", "twin");
    twins.refresh.hash = twins.access.hash;
    assert_invalid_input(store.rotate_refresh_token(twins).await);

    // The failures did not spend the presented token: a retry succeeds,
    // and is not mistaken for reuse.
    assert!(!usable(store, "twin-access", TokenKind::Access).await);
    let outcome = store
        .rotate_refresh_token(rotation("first-refresh", "second"))
        .await
        .expect("rotate");
    assert!(matches!(outcome, RotationOutcome::Rotated { .. }));
    let other = find(store, "taken-access", TokenKind::Access)
        .await
        .expect("untouched");
    assert_eq!(other.steam_id, bob());
}

async fn revoking_a_family_spares_other_families(store: &dyn AuthStore, _: &FixedClock) {
    issue_pair(store, "one", "family-1", alice()).await;
    issue_pair(store, "two", "family-2", alice()).await;

    assert_eq!(store.revoke_family("family-1").await.expect("revoke"), 2);
    assert_eq!(
        store.revoke_family("family-1").await.expect("revoke"),
        0,
        "revoking twice changes nothing"
    );
    assert_eq!(
        store.revoke_family("no-such-family").await.expect("revoke"),
        0
    );

    assert!(!usable(store, "one-access", TokenKind::Access).await);
    assert!(!usable(store, "one-refresh", TokenKind::Refresh).await);
    assert!(usable(store, "two-access", TokenKind::Access).await);
    assert!(usable(store, "two-refresh", TokenKind::Refresh).await);

    // The family stays closed.
    let issued = store
        .insert_tokens(vec![token(
            "one-more",
            TokenKind::Access,
            "family-1",
            alice(),
            T0 + 600,
        )])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::FamilyRevoked);
}

async fn signing_a_user_out_everywhere(store: &dyn AuthStore, _: &FixedClock) {
    issue_pair(store, "laptop", "family-laptop", alice()).await;
    issue_pair(store, "phone", "family-phone", alice()).await;
    issue_pair(store, "theirs", "family-theirs", bob()).await;
    store
        .put_code(code("pending-code", "family-pending", alice(), T0 + 60))
        .await
        .expect("put code");
    store
        .put_code(code("in-flight-code", "family-in-flight", alice(), T0 + 60))
        .await
        .expect("put code");
    store
        .put_code(code("their-code", "family-their-code", bob(), T0 + 60))
        .await
        .expect("put code");
    // One exchange is under way: its code is redeemed, its tokens not yet stored.
    assert!(matches!(
        redeem(store, "in-flight-code").await,
        CodeRedemption::Redeemed(_)
    ));

    assert_eq!(
        store
            .revoke_all_for_user(alice())
            .await
            .expect("revoke all"),
        4
    );
    assert_eq!(
        store
            .revoke_all_for_user(alice())
            .await
            .expect("revoke all"),
        0
    );

    for secret in ["laptop-access", "phone-access"] {
        assert!(!usable(store, secret, TokenKind::Access).await, "{secret}");
    }
    for secret in ["laptop-refresh", "phone-refresh"] {
        assert!(!usable(store, secret, TokenKind::Refresh).await, "{secret}");
    }
    // A code that was issued but not yet exchanged is dead too.
    assert_eq!(redeem(store, "pending-code").await, CodeRedemption::Invalid);
    // The exchange that was under way cannot complete.
    let issued = store
        .insert_tokens(vec![token(
            "in-flight-access",
            TokenKind::Access,
            "family-in-flight",
            alice(),
            T0 + 600,
        )])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::FamilyRevoked);

    // The other user notices nothing.
    assert!(usable(store, "theirs-access", TokenKind::Access).await);
    assert!(usable(store, "theirs-refresh", TokenKind::Refresh).await);
    assert!(matches!(
        redeem(store, "their-code").await,
        CodeRedemption::Redeemed(_)
    ));

    // Signing in again afterwards works: it starts a new family.
    issue_pair(store, "new", "family-new", alice()).await;
    assert!(usable(store, "new-access", TokenKind::Access).await);
}

async fn deleting_a_user_removes_what_was_issued_to_them(store: &dyn AuthStore, _: &FixedClock) {
    issue_pair(store, "mine", "family-mine", alice()).await;
    issue_pair(store, "theirs", "family-theirs", bob()).await;
    for (id, user) in [("tx-mine", alice()), ("tx-theirs", bob())] {
        store
            .put_transaction(pending(id, T0 + 600))
            .await
            .expect("put");
        store
            .set_transaction_user(id, user)
            .await
            .expect("set user")
            .expect("exists");
    }
    store
        .put_transaction(pending("tx-anonymous", T0 + 600))
        .await
        .expect("put");
    store
        .put_code(code("my-code", "family-my-code", alice(), T0 + 60))
        .await
        .expect("put code");
    store
        .put_code(code("their-code", "family-their-code", bob(), T0 + 60))
        .await
        .expect("put code");

    assert_eq!(store.delete_user(alice()).await.expect("delete user"), 2);
    assert_eq!(store.delete_user(alice()).await.expect("delete user"), 0);

    assert!(!usable(store, "mine-access", TokenKind::Access).await);
    assert!(!usable(store, "mine-refresh", TokenKind::Refresh).await);
    assert_eq!(store.get_transaction("tx-mine").await.expect("get"), None);
    assert_eq!(redeem(store, "my-code").await, CodeRedemption::Invalid);
    // Deleted, not merely revoked: nothing is left to purge for this user.
    assert_eq!(
        store
            .revoke_all_for_user(alice())
            .await
            .expect("revoke all"),
        0
    );
    // And the deleted families cannot be refilled by a request in flight.
    let issued = store
        .insert_tokens(vec![token(
            "late",
            TokenKind::Access,
            "family-my-code",
            alice(),
            T0 + 600,
        )])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::FamilyRevoked);

    assert!(usable(store, "theirs-access", TokenKind::Access).await);
    assert!(usable(store, "theirs-refresh", TokenKind::Refresh).await);
    for id in ["tx-theirs", "tx-anonymous"] {
        assert!(
            store.get_transaction(id).await.expect("get").is_some(),
            "{id}"
        );
    }
    assert!(matches!(
        redeem(store, "their-code").await,
        CodeRedemption::Redeemed(_)
    ));
}

async fn nonces_are_accepted_once(store: &dyn AuthStore, clock: &FixedClock) {
    let nonce = "2026-11-29T12:00:00Zabc123";
    assert!(store.remember_nonce(nonce, T0 + 300).await.expect("nonce"));
    assert!(!store.remember_nonce(nonce, T0 + 300).await.expect("nonce"));
    assert!(
        store
            .remember_nonce("2026-11-29T12:00:00Zabc124", T0 + 300)
            .await
            .expect("nonce")
    );
    // Nonces are compared exactly.
    assert!(
        store
            .remember_nonce(&nonce.to_lowercase(), T0 + 300)
            .await
            .expect("nonce")
    );

    // Past its expiry a nonce is still refused until it is purged...
    clock.set(T0 + 10_000);
    assert!(
        !store
            .remember_nonce(nonce, T0 + 20_000)
            .await
            .expect("nonce")
    );
    // ...and the refused attempt did not extend its life.
    let purged = store.purge_expired(T0 + 300).await.expect("purge");
    assert_eq!(purged.nonces, 3);
    assert!(
        store
            .remember_nonce(nonce, T0 + 20_000)
            .await
            .expect("nonce")
    );
}

async fn purge_removes_what_expired_and_reports_counts(store: &dyn AuthStore, clock: &FixedClock) {
    store
        .put_transaction(pending("tx-short", T0 + 100))
        .await
        .expect("put");
    store
        .put_transaction(pending("tx-long", T0 + 1_000))
        .await
        .expect("put");
    store
        .put_code(code("code-short", "family-a", alice(), T0 + 100))
        .await
        .expect("put code");
    store
        .put_code(code("code-spent", "family-b", alice(), T0 + 100))
        .await
        .expect("put code");
    store
        .put_code(code("code-long", "family-c", alice(), T0 + 1_000))
        .await
        .expect("put code");
    assert!(matches!(
        redeem(store, "code-spent").await,
        CodeRedemption::Redeemed(_)
    ));
    let issued = store
        .insert_tokens(vec![
            token(
                "access-short",
                TokenKind::Access,
                "family-b",
                alice(),
                T0 + 100,
            ),
            token(
                "refresh-long",
                TokenKind::Refresh,
                "family-b",
                alice(),
                T0 + 1_000,
            ),
            token("other-short", TokenKind::Access, "family-d", bob(), T0 + 50),
        ])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::Stored);
    store
        .remember_nonce("n-short", T0 + 100)
        .await
        .expect("nonce");
    store
        .remember_nonce("n-long", T0 + 1_000)
        .await
        .expect("nonce");
    store
        .insert_client(new_client("client-1"))
        .await
        .expect("insert");

    // Purging takes the instant it is given, not the clock's.
    clock.set(T0 + 5_000);
    assert_eq!(
        store.purge_expired(T0 + 99).await.expect("purge"),
        AuthPurge {
            tokens: 1,
            ..AuthPurge::default()
        }
    );
    assert_eq!(
        store.purge_expired(T0 + 100).await.expect("purge"),
        AuthPurge {
            transactions: 1,
            codes: 2,
            tokens: 1,
            nonces: 1,
        }
    );
    assert_eq!(
        store.purge_expired(T0 + 100).await.expect("purge"),
        AuthPurge::default()
    );

    clock.set(T0 + 500);
    assert!(
        store
            .get_transaction("tx-long")
            .await
            .expect("get")
            .is_some()
    );
    assert_eq!(store.get_transaction("tx-short").await.expect("get"), None);
    assert!(usable(store, "refresh-long", TokenKind::Refresh).await);
    // The tombstone is gone, so the spent code is now simply unknown: no
    // replay is reported and the family's remaining token survives.
    assert_eq!(redeem(store, "code-spent").await, CodeRedemption::Invalid);
    assert!(usable(store, "refresh-long", TokenKind::Refresh).await);
    assert!(matches!(
        redeem(store, "code-long").await,
        CodeRedemption::Redeemed(_)
    ));
    assert!(
        !store
            .remember_nonce("n-long", T0 + 1_000)
            .await
            .expect("nonce")
    );

    // Clients do not expire.
    assert_eq!(
        store.purge_expired(i64::MAX).await.expect("purge"),
        AuthPurge {
            transactions: 1,
            codes: 1,
            tokens: 1,
            nonces: 1,
        }
    );
    assert!(client_exists(store, "client-1").await);
}

async fn family_blocks_are_lifted_after_the_retention(store: &dyn AuthStore, clock: &FixedClock) {
    let retention = REVOKED_FAMILY_RETENTION_SECONDS as i64;
    let late = |secret: &str| {
        vec![token(
            secret,
            TokenKind::Access,
            FAMILY,
            alice(),
            T0 + 10 * retention,
        )]
    };
    store.revoke_family(FAMILY).await.expect("revoke");

    // Just before the retention is over, a purge leaves the block in place.
    store
        .purge_expired(T0 + retention - 1)
        .await
        .expect("purge");
    assert_eq!(
        store.insert_tokens(late("early")).await.expect("insert"),
        TokenIssue::FamilyRevoked
    );

    // Revoking again does not restart the retention.
    clock.set(T0 + retention - 1);
    store.revoke_family(FAMILY).await.expect("revoke");
    store.purge_expired(T0 + retention).await.expect("purge");
    assert_eq!(
        store.insert_tokens(late("after")).await.expect("insert"),
        TokenIssue::Stored
    );
}

/// A second Steam login must not be able to take over a pending
/// authorization: whoever follows an attacker's login link would otherwise
/// sign in to the attacker's transaction.
async fn the_user_of_a_pending_authorization_is_bound_once(store: &dyn AuthStore, _: &FixedClock) {
    store
        .put_transaction(pending("tx-1", T0 + 600))
        .await
        .expect("park");
    let bound = store
        .set_transaction_user("tx-1", alice())
        .await
        .expect("first login")
        .expect("found");
    assert_eq!(bound.steam_id, Some(alice()));

    assert_eq!(
        store
            .set_transaction_user("tx-1", bob())
            .await
            .expect("second login"),
        None,
        "the transaction changed hands"
    );
    // Not even the same account binds twice: a second login is a replay.
    assert_eq!(
        store
            .set_transaction_user("tx-1", alice())
            .await
            .expect("repeated login"),
        None
    );
    let found = store
        .get_transaction("tx-1")
        .await
        .expect("get")
        .expect("exists");
    assert_eq!(found.steam_id, Some(alice()));
}

/// Validity is judged against a clock that can be set back (an NTP
/// correction, a restored virtual machine). Whatever was once found
/// expired must stay dead.
async fn expiry_is_final_even_when_the_clock_steps_back(store: &dyn AuthStore, clock: &FixedClock) {
    let issued = store
        .insert_tokens(vec![
            token("access", TokenKind::Access, FAMILY, alice(), T0 + 3_600),
            token("refresh", TokenKind::Refresh, FAMILY, alice(), T0 + 3_600),
        ])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::Stored);
    store
        .put_code(code("the-code", "family-code", alice(), T0 + 3_600))
        .await
        .expect("put code");
    for id in ["tx-get", "tx-set"] {
        store
            .put_transaction(pending(id, T0 + 3_600))
            .await
            .expect("park");
    }

    clock.advance(3_601);
    assert!(!usable(store, "access", TokenKind::Access).await);
    assert_eq!(
        store
            .rotate_refresh_token(rotation("refresh", "next"))
            .await
            .expect("rotate"),
        RotationOutcome::Invalid
    );
    assert_eq!(redeem(store, "the-code").await, CodeRedemption::Invalid);
    assert_eq!(store.get_transaction("tx-get").await.expect("get"), None);
    assert_eq!(
        store
            .set_transaction_user("tx-set", alice())
            .await
            .expect("set user"),
        None
    );

    // Two minutes back: by the clock alone everything would be valid again.
    clock.advance(-120);
    assert!(
        !usable(store, "access", TokenKind::Access).await,
        "an expired access token is accepted again"
    );
    assert!(!usable(store, "refresh", TokenKind::Refresh).await);
    assert_eq!(
        store
            .rotate_refresh_token(rotation("refresh", "next"))
            .await
            .expect("rotate"),
        RotationOutcome::Invalid
    );
    assert!(!usable(store, "next-access", TokenKind::Access).await);
    assert_eq!(redeem(store, "the-code").await, CodeRedemption::Invalid);
    for id in ["tx-get", "tx-set"] {
        assert_eq!(store.get_transaction(id).await.expect("get"), None, "{id}");
        assert_eq!(
            store.take_transaction(id).await.expect("take"),
            None,
            "{id}"
        );
    }
}

/// Signing out everywhere must also end a consent page that is still open:
/// submitting it afterwards would start a fresh family.
async fn signing_a_user_out_cancels_their_pending_authorizations(
    store: &dyn AuthStore,
    _: &FixedClock,
) {
    for (id, user) in [
        ("tx-mine", Some(alice())),
        ("tx-theirs", Some(bob())),
        ("tx-anonymous", None),
    ] {
        store
            .put_transaction(pending(id, T0 + 600))
            .await
            .expect("park");
        if let Some(user) = user {
            store
                .set_transaction_user(id, user)
                .await
                .expect("login")
                .expect("found");
        }
    }

    store
        .revoke_all_for_user(alice())
        .await
        .expect("revoke all");

    assert_eq!(store.get_transaction("tx-mine").await.expect("get"), None);
    assert_eq!(store.take_transaction("tx-mine").await.expect("take"), None);
    for id in ["tx-theirs", "tx-anonymous"] {
        assert!(
            store.get_transaction(id).await.expect("get").is_some(),
            "{id}"
        );
    }
}

/// A replayed code whose tombstone was purged is merely unknown; it cannot
/// be redeemed a second time.
async fn a_code_cannot_be_redeemed_twice_even_after_purge(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    store
        .put_code(code("code-1", FAMILY, alice(), T0 + 60))
        .await
        .expect("put code");
    assert!(matches!(
        redeem(store, "code-1").await,
        CodeRedemption::Redeemed(_)
    ));
    clock.advance(61);
    store.purge_expired(T0 + 61).await.expect("purge");
    assert_eq!(redeem(store, "code-1").await, CodeRedemption::Invalid);
}

/// Rotating with another client's id, presenting an access token as a
/// refresh token, and rotating into a revoked family all fail, the last
/// one even after the family block has been purged.
async fn rotation_cannot_be_abused_across_clients_kinds_or_revocation(
    store: &dyn AuthStore,
    clock: &FixedClock,
) {
    issue_pair(store, "first", FAMILY, alice()).await;
    let by_other_client = RefreshRotation {
        client_id: "other-client".to_owned(),
        ..rotation("first-refresh", "stolen")
    };
    assert_eq!(
        store
            .rotate_refresh_token(by_other_client)
            .await
            .expect("rotate"),
        RotationOutcome::Invalid
    );
    assert_eq!(
        store
            .rotate_refresh_token(rotation("first-access", "confused"))
            .await
            .expect("rotate"),
        RotationOutcome::Invalid
    );
    assert!(!usable(store, "first-refresh", TokenKind::Access).await);

    store.revoke_family(FAMILY).await.expect("revoke");
    assert_eq!(
        store
            .rotate_refresh_token(rotation("first-refresh", "revoked"))
            .await
            .expect("rotate"),
        RotationOutcome::Invalid
    );
    // A day later the family block is gone, the token's own flag is not.
    clock.advance(REVOKED_FAMILY_RETENTION_SECONDS as i64);
    store
        .purge_expired(T0 + REVOKED_FAMILY_RETENTION_SECONDS as i64)
        .await
        .expect("purge");
    assert_eq!(
        store
            .rotate_refresh_token(rotation("first-refresh", "later"))
            .await
            .expect("rotate"),
        RotationOutcome::Invalid
    );
    for successor in ["stolen", "confused", "revoked", "later"] {
        assert!(
            !usable(store, &format!("{successor}-access"), TokenKind::Access).await,
            "{successor}"
        );
    }
}

async fn hostile_strings_are_stored_literally(store: &dyn AuthStore, _: &FixedClock) {
    let nasty = "Robert'); DROP TABLE tokens;-- % _ \\ \"quoted\" 名前 🎮";

    let client = NewOAuthClient {
        client_id: nasty.to_owned(),
        client_name: Some(nasty.to_owned()),
        redirect_uris: vec![
            nasty.to_owned(),
            "https://example.test/cb?a=1&b='2'".to_owned(),
        ],
    };
    store.insert_client(client.clone()).await.expect("insert");
    let found = store.get_client(nasty).await.expect("get").expect("exists");
    assert_eq!(found.client_name, client.client_name);
    assert_eq!(found.redirect_uris, client.redirect_uris);
    // `%` and `_` in an id are not patterns.
    assert!(!client_exists(store, "%").await);
    assert!(!client_exists(store, &nasty.replace('_', "x")).await);

    let transaction = NewPendingAuthorization {
        id: nasty.to_owned(),
        client_id: nasty.to_owned(),
        client_name: nasty.to_owned(),
        state: Some(nasty.to_owned()),
        scope: nasty.to_owned(),
        csrf_secret: nasty.to_owned(),
        ..pending("unused", T0 + 600)
    };
    store.put_transaction(transaction).await.expect("put");
    let found = store
        .take_transaction(nasty)
        .await
        .expect("take")
        .expect("exists");
    assert_eq!(found.state.as_deref(), Some(nasty));
    assert_eq!(found.csrf_secret, nasty);

    let mut hostile_token = token(nasty, TokenKind::Access, nasty, alice(), T0 + 600);
    hostile_token.client_id = nasty.to_owned();
    hostile_token.scope = nasty.to_owned();
    hostile_token.resource = Some(nasty.to_owned());
    let issued = store
        .insert_tokens(vec![hostile_token])
        .await
        .expect("insert tokens");
    assert_eq!(issued, TokenIssue::Stored);
    let found = find(store, nasty, TokenKind::Access).await.expect("exists");
    assert_eq!(found.family_id, nasty);
    assert_eq!(found.resource.as_deref(), Some(nasty));

    assert_eq!(store.revoke_family("%").await.expect("revoke"), 0);
    assert_eq!(store.revoke_family(nasty).await.expect("revoke"), 1);
    assert!(store.remember_nonce(nasty, T0 + 60).await.expect("nonce"));
    assert!(!store.remember_nonce(nasty, T0 + 60).await.expect("nonce"));
}

/// The scenario as the review ran it, at the default cap: a thousand
/// anonymous registrations while one client is in the middle of its first
/// authorization.
#[tokio::test]
async fn a_thousand_registrations_do_not_evict_a_client_that_is_signing_in() {
    let clock = clock();
    let store = SqliteAuthStore::new(in_memory_db(&clock).await);
    store
        .insert_client(new_client("victim"))
        .await
        .expect("register");
    let mut refused = 0;
    for n in 0..DEFAULT_MAX_OAUTH_CLIENTS {
        match store.insert_client(new_client(&format!("flood-{n}"))).await {
            Ok(_) => {}
            Err(error) => {
                assert_refused(Err(error));
                refused += 1;
            }
        }
    }
    assert_eq!(refused, 1);
    assert!(client_exists(&store, "victim").await);
}

#[test]
fn debug_output_shows_no_secrets() {
    let secret_values = ["csrf-s3cret", "client-st4te", "pkce-ch4llenge"];
    let new_pending = NewPendingAuthorization {
        state: Some("client-st4te".to_owned()),
        code_challenge: "pkce-ch4llenge".to_owned(),
        csrf_secret: "csrf-s3cret".to_owned(),
        ..pending("tx-1", T0 + 600)
    };
    let stored = PendingAuthorization {
        id: new_pending.id.clone(),
        client_id: new_pending.client_id.clone(),
        client_name: new_pending.client_name.clone(),
        redirect_uri: new_pending.redirect_uri.clone(),
        state: new_pending.state.clone(),
        code_challenge: new_pending.code_challenge.clone(),
        scope: new_pending.scope.clone(),
        resource: new_pending.resource.clone(),
        csrf_secret: new_pending.csrf_secret.clone(),
        steam_id: Some(alice()),
        created_at: T0,
        expires_at: T0 + 600,
    };
    let new_code = NewAuthorizationCode {
        code_challenge: "pkce-ch4llenge".to_owned(),
        ..code("the-code-s3cret", FAMILY, alice(), T0 + 60)
    };
    let redeemed = CodeRedemption::Redeemed(AuthorizationCode {
        family_id: FAMILY.to_owned(),
        client_id: CLIENT.to_owned(),
        steam_id: alice(),
        redirect_uri: new_code.redirect_uri.clone(),
        code_challenge: new_code.code_challenge.clone(),
        scope: new_code.scope.clone(),
        resource: None,
        created_at: T0,
        expires_at: T0 + 60,
    });
    let new_token = token("the-token-s3cret", TokenKind::Access, FAMILY, alice(), T0);
    let rotation = rotation("the-refresh-s3cret", "successor-s3cret");

    let shown = [
        format!("{new_pending:?}"),
        format!("{stored:?}"),
        format!("{new_code:?}"),
        format!("{redeemed:?}"),
        format!("{new_token:?}"),
        format!("{rotation:?}"),
    ];
    for text in &shown {
        for secret in secret_values {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(!text.contains("s3cret"), "{text}");
    }
    // What identifies the record for a log line is still there.
    assert!(shown[0].contains("tx-1") && shown[0].contains("[redacted]"));
    assert!(shown[1].contains(&alice().to_string()));
    // A present and an absent state can be told apart without showing it.
    let without_state = NewPendingAuthorization {
        state: None,
        ..pending("tx-2", T0 + 600)
    };
    assert!(format!("{without_state:?}").contains("state: None"));
    assert!(shown[0].contains("state: Some([redacted])"));
}
