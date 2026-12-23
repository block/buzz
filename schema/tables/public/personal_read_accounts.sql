-- Private accessory read progress. Never included in Nostr event queries.
-- A frontier is the relay arrival time (events.received_at) of the message a
-- context was read through; the unread cutoff alone is signed event time. An
-- empty root_id denotes a channel frontier.
-- started_at is the actor's first read intent. NULL until then: an account
-- can exist before its actor has started.
CREATE TABLE personal_read_accounts (
    community_id UUID NOT NULL,
    actor BYTEA NOT NULL CHECK (octet_length(actor) = 32),
    started_at TIMESTAMPTZ,
    -- Per-actor change counter. Each personal write the actor makes takes this
    -- row, increments seq and stamps the frontier row it changed, so seq
    -- order is commit order. It is the personal half of the activity marker.
    seq BIGINT NOT NULL DEFAULT 0,
    -- The seq of the actor's newest forced reset: an activity `since` read
    -- whose marker counter is below it rebuilds the list. A write that
    -- changes what kind of row a conversation is sets it, in its own
    -- transaction, together with seq.
    reset_seq BIGINT NOT NULL DEFAULT 0,
    -- The person's first mark or unread; a carryover, a set_state or a
    -- set_follow of any kind leaves it open, and a carryover after it changes
    -- nothing. NULL: still open.
    carry_closed_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, actor)
);
