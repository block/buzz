SET LOCAL lock_timeout = '5s';

-- A reader's own read marker for a message that mentions them through a group
-- (`g` tag), written only when they read that one message (`mark_read`).
-- The mention itself is not stored: the relay resolves a `g` tag against the
-- reader's current groups at read time, so there is no row per member when a
-- message is sent. Mirrors what event_mentions.read_at does for a `p` mention.
-- A new, empty table, so its indexes are built inline.
CREATE TABLE group_mention_reads (
    community_id     UUID NOT NULL,
    actor            BYTEA NOT NULL CHECK (octet_length(actor) = 32),
    event_id         BYTEA NOT NULL CHECK (octet_length(event_id) = 32),
    event_created_at TIMESTAMPTZ NOT NULL,
    channel_id       UUID NOT NULL,
    -- The event's arrival (events.received_at), and its thread root when it is
    -- a reply: the keys the read position of its channel or thread compares to.
    received_at      TIMESTAMPTZ NOT NULL,
    root_id          BYTEA,
    read_at          TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, actor, event_id)
);

-- Removing a message removes its markers (supersede, deletion, purge), by
-- (community_id, event_id) with no actor, as event_mentions does.
CREATE INDEX idx_group_mention_reads_community_event
    ON group_mention_reads (community_id, event_id);
