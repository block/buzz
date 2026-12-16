-- The per-user channel index; see schema/tables/public/user_channels.sql.
-- Its writer is an outbox worker, which writes one user's rows per
-- transaction under community admission (docs/database.md). A new, empty
-- table: the backfill and the readers are separate steps. The worker is off
-- by default (BUZZ_USER_CHANNELS_INDEX); this release ships the table, its
-- deletion coverage and the queueing of work, and a later release turns the
-- writer on.
SET LOCAL lock_timeout = '5s';
CREATE TABLE user_channels (
    community_id UUID NOT NULL,
    pubkey_hex   VARCHAR(64) NOT NULL,
    channel_id   UUID NOT NULL,
    role         TEXT NOT NULL,
    joined_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, pubkey_hex, channel_id)
);
