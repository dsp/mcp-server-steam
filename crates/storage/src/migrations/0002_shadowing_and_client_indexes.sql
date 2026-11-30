-- Schema version 2.

-- A temporary memory (one with an expiry) no longer replaces the lasting
-- memory on the same subject: it is stored next to it and takes precedence
-- only while it is live. Several rows of one user may therefore share a
-- dedup key, of which at most one is lasting. The old index allowed only
-- one row per key; every row it admitted satisfies the new one.
DROP INDEX memories_user_dedup_key;

CREATE UNIQUE INDEX memories_user_lasting_dedup_key
    ON memories (steam_id, dedup_key)
    WHERE dedup_key IS NOT NULL AND expires_at IS NULL;

-- Finds every memory on a subject, lasting or temporary, when one is saved.
CREATE INDEX memories_user_dedup_key
    ON memories (steam_id, dedup_key) WHERE dedup_key IS NOT NULL;

-- Registering a client at the cap asks, per candidate for eviction, whether
-- it still holds anything live. Without these that is a scan of each table.
CREATE INDEX tokens_client_id ON tokens (client_id);
CREATE INDEX authorization_codes_client_id ON authorization_codes (client_id);
CREATE INDEX authorization_transactions_client_id
    ON authorization_transactions (client_id);
