-- A reader's own read marker for a message that mentions them through a group
-- (`g` tag), written only when they read that one message (`mark_read`).
-- Nothing is stored per member when the message is sent: the relay resolves a
-- `g` tag against the reader's current groups at read time. Mirrors what
-- event_mentions.read_at does for a `p` mention. Keyed by (community, reader,
-- event); `received_at` and `root_id` are what the read position of the
-- event's channel or thread compares to, as on event_mentions.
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

CREATE INDEX idx_group_mention_reads_community_event
    ON group_mention_reads (community_id, event_id);
