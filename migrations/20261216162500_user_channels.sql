-- The per-user channel index; see schema/tables/public/user_channels.sql.
-- Its writer is an outbox worker, which writes one user's rows per
-- transaction under community admission (docs/database.md). A new, empty
-- table: the backfill and the readers are separate steps. This release ships
-- the table, its deletion coverage, the queueing of work and the worker, and
-- every relay that runs it starts writing rows, so every deletion executor
-- must already list the table (chart README, Upgrades).
SET LOCAL lock_timeout = '5s';
CREATE TABLE user_channels (
    community_id UUID NOT NULL,
    pubkey_hex   VARCHAR(64) NOT NULL,
    channel_id   UUID NOT NULL,
    role         TEXT NOT NULL,
    joined_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, pubkey_hex, channel_id)
);
