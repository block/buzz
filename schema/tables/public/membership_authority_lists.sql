-- ── Membership authority lists (NIP-MA) ───────────────────────────────────────
-- The id and key set of a channel's current authority list and of every list
-- accepted since its oldest pending request was stored, so a decision can cite
-- a list a newer one has replaced. `seq` counts a channel's accepted lists
-- from 1. `created_at` is the list event's own, which with `list_id` keeps the
-- ordering the next list must beat even if the relay's copy of the current list
-- is taken down. Written in the transaction that accepts a list.
-- `removed` is the keys the list dropped, other than a key that was a `writer`
-- when it went. `handoff` marks a list that handed the channel to another key
-- or to the relay: it is served, and its row kept, for as long as the channel
-- is, until the outgoing key's own newer list replaces it.
-- `blocked` is the keys the list names a `writer` and the writers it removed:
-- the keys that may not read it, whatever else would let them.
-- `readers_known` is FALSE for a row written before `removed` and `blocked`
-- existed: the reader then uses the channel's membership rows, as that relay did.
CREATE TABLE membership_authority_lists (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    list_id BYTEA NOT NULL CHECK (octet_length(list_id) = 32),
    seq BIGINT NOT NULL CHECK (seq > 0),
    created_at TIMESTAMPTZ NOT NULL,
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    members BYTEA[] NOT NULL,
    removed BYTEA[] NOT NULL DEFAULT '{}',
    handoff BOOLEAN NOT NULL DEFAULT FALSE,
    blocked BYTEA[] NOT NULL DEFAULT '{}',
    readers_known BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (community_id, channel_id, list_id)
);

CREATE UNIQUE INDEX membership_authority_lists_seq
    ON membership_authority_lists (community_id, channel_id, seq);
