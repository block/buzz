-- Membership authority (NIP-MA): the lists a channel's authority had accepted
-- and the requests waiting on its decision.
--
-- `membership_authority_lists` keeps the id and key set of the current list
-- and of every list accepted since the oldest pending request was stored, so
-- the relay can check a decision's cited list after a newer one has replaced
-- it (the replaced kind:39002 is hard-deleted). `seq` counts a channel's
-- accepted lists from 1. `created_at` is the list event's own: with `list_id`
-- it is the position the next list must beat, kept even if an operator takes
-- the stored list event down.
--
-- `membership_authority_requests` has one row per request stored in a channel
-- with an authority. `after_seq` is the `seq` of the channel's current list
-- when the request was stored (0 for none): only a later list can settle it.
-- `decision_id` is the kind:9023 that decided it, NULL while pending.
--
-- `membership_authority_request_events` records the id of every event stored as
-- a request, and nothing else. A request is a kind:9000 or 9001 that account
-- erasure must delete, while an ordinary command of the same kind stays, and
-- the request's row above goes when it is withdrawn, taken down or erased. This
-- table keeps the distinction until the event itself is erased.
--
-- New tables with no history: old relays ignore them.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE IF NOT EXISTS membership_authority_lists (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    list_id BYTEA NOT NULL CHECK (octet_length(list_id) = 32),
    seq BIGINT NOT NULL CHECK (seq > 0),
    created_at TIMESTAMPTZ NOT NULL,
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    members BYTEA[] NOT NULL,
    PRIMARY KEY (community_id, channel_id, list_id)
);

CREATE UNIQUE INDEX IF NOT EXISTS membership_authority_lists_seq
    ON membership_authority_lists (community_id, channel_id, seq);

CREATE TABLE IF NOT EXISTS membership_authority_requests (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    request_id BYTEA NOT NULL CHECK (octet_length(request_id) = 32),
    pubkey BYTEA NOT NULL CHECK (octet_length(pubkey) = 32),
    after_seq BIGINT NOT NULL CHECK (after_seq >= 0),
    decision_id BYTEA CHECK (octet_length(decision_id) = 32),
    PRIMARY KEY (community_id, channel_id, request_id)
);

CREATE INDEX IF NOT EXISTS membership_authority_requests_pending
    ON membership_authority_requests (community_id, channel_id, pubkey)
    WHERE decision_id IS NULL;

-- The channels a key has requests in, which decide the requests and decisions
-- it may read of a channel it is no member of (`Db::request_read_channels`).
-- The primary key has `channel_id` ahead of the key, so without this that read
-- would scan every request of the community, or, as it did before, read the
-- `events` table, a read that waits behind any lock on it.
CREATE INDEX IF NOT EXISTS membership_authority_requests_pubkey
    ON membership_authority_requests (community_id, pubkey);

CREATE INDEX IF NOT EXISTS membership_authority_requests_decision
    ON membership_authority_requests (community_id, decision_id)
    WHERE decision_id IS NOT NULL;

-- Account deletion finds a request by its event id alone: the PK has
-- `channel_id` between the community and the request, and decided requests are
-- kept, so without this each lookup would scan the whole table.
CREATE INDEX IF NOT EXISTS membership_authority_requests_request
    ON membership_authority_requests (community_id, request_id);

CREATE TABLE IF NOT EXISTS membership_authority_request_events (
    community_id UUID NOT NULL,
    request_id BYTEA NOT NULL CHECK (octet_length(request_id) = 32),
    PRIMARY KEY (community_id, request_id)
);
