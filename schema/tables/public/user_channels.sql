-- ── User channels ─────────────────────────────────────────────────────────────
-- The per-user index of channel memberships: one row for each (community,
-- pubkey, channel) where the user is an active member, with the role and join
-- time. It serves display lists only (the channels a user sees). Every
-- authorization read stays on the channel-keyed `channel_members` rows.
--
-- The rows belong to the user key (community + pubkey). An outbox worker
-- writes them, one user per transaction, from items that each membership
-- change queued in its own transaction (`outbox`, kind `user_channels`). No
-- membership transaction writes this table. An item names a channel and the
-- users to reconcile; the worker reads each user's current `channel_members`
-- row and upserts or deletes the index row. Delivery is at least once and the
-- item is idempotent. The index keeps a row for an archived or soft-deleted
-- channel, as `channel_members` does: a reader fetches the channels by key
-- and drops the ones that are missing or deleted. User deletion deletes a
-- user's rows in that user's own transactions. No triggers, functions or
-- foreign keys.
--
-- The primary key leads with the user, so a user's list, a user's deletion
-- and a community's purge are all key-ordered scans.

CREATE TABLE user_channels (
    community_id UUID NOT NULL,
    pubkey_hex   VARCHAR(64) NOT NULL,
    channel_id   UUID NOT NULL,
    role         TEXT NOT NULL,
    joined_at    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, pubkey_hex, channel_id)
);
