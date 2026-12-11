-- ── User mentions ─────────────────────────────────────────────────────────────
-- The per-user index of mentions: one row for each (community, mentioned
-- pubkey, event), with the channel, time and kind a reader needs to page it
-- and fetch the events by key. It holds no event body. `channel_id` is the
-- all-zero channel id for an event with no channel.
--
-- The rows belong to the user key (community + pubkey). An outbox worker
-- writes them, one user per transaction, from items that an event's write, or
-- a path that removes its mention rows, queued in its own transaction
-- (`outbox`, kind `user_mentions`). Neither the event transaction nor a
-- removal path writes this table. An item names an event and the recipients
-- to reconcile; the worker reads whether the event is live and which
-- recipients `event_mentions` holds now, then upserts or deletes each
-- recipient's row. Delivery is at least once and the item is idempotent. A
-- row can name an event that has since been removed or soft-deleted until
-- the cleanup item runs: a reader fetches the events by key and drops the
-- ones that are missing or deleted. `event_mentions` stays the source for
-- `#p` reads, activity and search until the readers move. User deletion
-- deletes a user's rows in that user's own transactions. No triggers,
-- functions or foreign keys.
--
-- The primary key leads with the user, so a user's rows, a user's deletion and
-- a community's purge are all key-ordered scans; no index by event is needed.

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
