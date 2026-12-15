-- ── Membership authority lists (NIP-MA) ───────────────────────────────────────
-- The id and key set of a channel's current authority list and of every list
-- accepted since its oldest pending request was stored, so a decision can cite
-- a list a newer one has replaced. `seq` counts a channel's accepted lists
-- from 1. `created_at` is the list event's own, which with `list_id` keeps the
-- ordering the next list must beat even if the relay's copy of the current list
-- is taken down. Written in the transaction that accepts a list.
CREATE TABLE membership_authority_lists (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    list_id BYTEA NOT NULL CHECK (octet_length(list_id) = 32),
    seq BIGINT NOT NULL CHECK (seq > 0),
    created_at TIMESTAMPTZ NOT NULL,
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    members BYTEA[] NOT NULL,
    PRIMARY KEY (community_id, channel_id, list_id)
);

CREATE UNIQUE INDEX membership_authority_lists_seq
    ON membership_authority_lists (community_id, channel_id, seq);
