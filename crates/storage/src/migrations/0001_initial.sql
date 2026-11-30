-- Schema version 1.
--
-- Conventions: instants are unix seconds, Steam ids are the steamid64 as an
-- INTEGER (it fits in 63 bits), secrets are stored only as their SHA-256
-- (32-byte BLOB). Every table is STRICT so a bug cannot store a value of
-- the wrong type.

CREATE TABLE memories (
    -- Insertion order. Breaks ties between memories of the same second, so
    -- "newest first" stays deterministic although ids are random.
    seq        INTEGER PRIMARY KEY,
    id         TEXT    NOT NULL UNIQUE,
    steam_id   INTEGER NOT NULL,
    text       TEXT    NOT NULL,
    -- The rule as JSON; NULL makes the memory a note.
    rule       TEXT,
    -- Rule::dedup_key of the rule; NULL exactly when rule is NULL.
    dedup_key  TEXT,
    source     TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    expires_at INTEGER,
    CHECK ((rule IS NULL) = (dedup_key IS NULL))
) STRICT;

CREATE UNIQUE INDEX memories_user_dedup_key
    ON memories (steam_id, dedup_key) WHERE dedup_key IS NOT NULL;
CREATE INDEX memories_user_newest ON memories (steam_id, updated_at DESC, seq DESC);
CREATE INDEX memories_expires_at ON memories (expires_at) WHERE expires_at IS NOT NULL;

CREATE TABLE recommendation_log (
    seq      INTEGER PRIMARY KEY,
    steam_id INTEGER NOT NULL,
    app_id   INTEGER NOT NULL,
    at       INTEGER NOT NULL,
    outcome  TEXT    NOT NULL
) STRICT;

CREATE INDEX recommendation_log_user_at ON recommendation_log (steam_id, at DESC);
CREATE INDEX recommendation_log_at ON recommendation_log (at);

CREATE TABLE cache (
    namespace  TEXT    NOT NULL,
    key        TEXT    NOT NULL,
    value      TEXT    NOT NULL,
    stored_at  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (namespace, key)
) STRICT, WITHOUT ROWID;

CREATE INDEX cache_expires_at ON cache (expires_at);

-- Keeps its rowid: it is the registration order used to pick an eviction
-- victim among clients registered in the same second.
CREATE TABLE oauth_clients (
    client_id     TEXT    PRIMARY KEY,
    client_name   TEXT,
    -- JSON array of strings.
    redirect_uris TEXT    NOT NULL,
    created_at    INTEGER NOT NULL,
    last_used_at  INTEGER
) STRICT;

CREATE TABLE authorization_transactions (
    id             TEXT    PRIMARY KEY,
    client_id      TEXT    NOT NULL,
    client_name    TEXT    NOT NULL,
    redirect_uri   TEXT    NOT NULL,
    state          TEXT,
    code_challenge TEXT    NOT NULL,
    scope          TEXT    NOT NULL,
    resource       TEXT,
    csrf_secret    TEXT    NOT NULL,
    steam_id       INTEGER,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX authorization_transactions_expires_at ON authorization_transactions (expires_at);
CREATE INDEX authorization_transactions_steam_id
    ON authorization_transactions (steam_id) WHERE steam_id IS NOT NULL;

CREATE TABLE authorization_codes (
    code_hash      BLOB    PRIMARY KEY,
    family_id      TEXT    NOT NULL,
    client_id      TEXT    NOT NULL,
    steam_id       INTEGER NOT NULL,
    redirect_uri   TEXT    NOT NULL,
    code_challenge TEXT    NOT NULL,
    scope          TEXT    NOT NULL,
    resource       TEXT,
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER NOT NULL,
    -- Set when the code is exchanged. The row then stays until expires_at
    -- as a tombstone, so a second exchange is recognised as a replay.
    redeemed_at    INTEGER
) STRICT, WITHOUT ROWID;

CREATE INDEX authorization_codes_expires_at ON authorization_codes (expires_at);
CREATE INDEX authorization_codes_steam_id ON authorization_codes (steam_id);

CREATE TABLE tokens (
    token_hash BLOB    PRIMARY KEY,
    kind       TEXT    NOT NULL CHECK (kind IN ('access', 'refresh')),
    family_id  TEXT    NOT NULL,
    client_id  TEXT    NOT NULL,
    steam_id   INTEGER NOT NULL,
    scope      TEXT    NOT NULL,
    resource   TEXT,
    issued_at  INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    -- Set when a refresh token is rotated. Presenting it again is the
    -- signal that it leaked.
    used_at    INTEGER,
    revoked    INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1))
) STRICT, WITHOUT ROWID;

CREATE INDEX tokens_family_id ON tokens (family_id);
CREATE INDEX tokens_steam_id ON tokens (steam_id);
CREATE INDEX tokens_expires_at ON tokens (expires_at);

-- Families that must not receive new tokens. A token's own `revoked` flag
-- cannot stop a request that is still about to insert tokens.
CREATE TABLE revoked_families (
    family_id  TEXT    PRIMARY KEY,
    revoked_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX revoked_families_revoked_at ON revoked_families (revoked_at);

CREATE TABLE openid_nonces (
    nonce_hash BLOB    PRIMARY KEY,
    expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX openid_nonces_expires_at ON openid_nonces (expires_at);
