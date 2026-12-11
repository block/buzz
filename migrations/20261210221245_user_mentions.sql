-- The per-user mentions index; see schema/tables/public/user_mentions.sql.
-- Its writer is an outbox worker, which writes one user's rows per
-- transaction under community admission (docs/database.md). A new, empty
-- table: the backfill is a separate step. The worker is off by default
-- (BUZZ_USER_MENTIONS_INDEX); this release ships the table and its deletion
-- coverage, and a later release turns the writer on. A second new, empty,
-- deployment-global table holds the marker that says the index was
-- activated; it needs no seed row.
SET LOCAL lock_timeout = '5s';
CREATE TABLE user_mentions (
    community_id     UUID NOT NULL,
    pubkey_hex       VARCHAR(64) NOT NULL,
    event_id         BYTEA NOT NULL,
    event_created_at TIMESTAMPTZ NOT NULL,
    channel_id       UUID NOT NULL,
    event_kind       INT NOT NULL,
    PRIMARY KEY (community_id, pubkey_hex, event_id)
);
CREATE INDEX idx_user_mentions_pubkey_created
    ON user_mentions (community_id, pubkey_hex, event_created_at DESC);

CREATE TABLE user_mentions_activation (
    singleton    BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    activated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO _operator_global_tables (table_name, reason) VALUES
    ('user_mentions_activation', 'one marker row saying the per-user mentions index was activated for the whole deployment; never tenant data');
