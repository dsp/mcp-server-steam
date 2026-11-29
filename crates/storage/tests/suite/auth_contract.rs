//! Behaviour every `AuthStore` must have, run against SQLite and against
//! the in-memory store.

use std::sync::Arc;

use steam_mcp_core::SteamId;
use steam_mcp_core::testing::FixedClock;
use steam_mcp_storage::{
    AuthPurge, AuthStore, AuthorizationCode, CodeRedemption, InMemoryAuthStore,
    NewAuthorizationCode, NewOAuthClient, NewPendingAuthorization, NewToken, OAuthClient,
    PendingAuthorization, REVOKED_FAMILY_RETENTION_SECONDS, RefreshRotation, RotationOutcome,
    SecretHash, SqliteAuthStore, SuccessorToken, TokenIssue, TokenKind, TokenRecord,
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
    never_used_clients_are_evicted_before_used_ones,
    least_recently_used_client_goes_when_all_were_used,
    pending_authorization_lifecycle,
    pending_authorization_expires,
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

async fn never_used_clients_are_evicted_before_used_ones(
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

    // Each new registration displaces the oldest client nobody ever used,
    // even though "used" is older and was last active before they registered.
    clock.advance(10);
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

    // A flood only ever churns through its own registrations.
    for i in 0..20 {
        clock.advance(1);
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

async fn least_recently_used_client_goes_when_all_were_used(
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

    store.insert_client(new_client("d")).await.expect("insert");
    assert!(!client_exists(store, "b").await);
    for id in ["a", "c", "d"] {
        assert!(client_exists(store, id).await, "client {id}");
    }

    // "d" has never been used, so it is the next to go, not "c".
    store.insert_client(new_client("e")).await.expect("insert");
    assert!(!client_exists(store, "d").await);
    assert!(client_exists(store, "c").await);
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

    // Revoked.
    assert_eq!(store.revoke_family(FAMILY).await.expect("revoke"), 2);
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
