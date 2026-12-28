-- One shared row per thread with at least one reply: its newest reply. A
-- cache of the event log that a read verifies and rebuilds.
-- See docs/buzz-v1-activity.md.
CREATE TABLE thread_heads (
    community_id UUID NOT NULL,
    root_id BYTEA NOT NULL CHECK (octet_length(root_id) = 32),
    channel_id UUID NOT NULL,
    -- Relay arrival (events.received_at) of the newest reply.
    activity_at TIMESTAMPTZ,
    activity_id BYTEA CHECK (octet_length(activity_id) = 32),
    activity_created_at TIMESTAMPTZ,
    activity_pubkey BYTEA CHECK (octet_length(activity_pubkey) = 32),
    activity_text TEXT,
    -- Author time of the newest stored reply the row accounts for. NULL until
    -- the on-read fill has merged the thread's stored history.
    seen_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL,
    -- The newest reply by anyone other than the newest reply's author: its id,
    -- author time and relay arrival. It decides unread for that author.
    -- NULL: none, or not known. No CHECK, as in migration 20261219233015.
    other_id BYTEA,
    other_created_at TIMESTAMPTZ,
    other_received_at TIMESTAMPTZ,
    -- The newest attention-earning reply by a person (an author with no
    -- users.agent_owner_pubkey): its id, author time and relay arrival.
    -- `person_known_from` is the bounded scan floor when a repair rebuild hit
    -- FILL_SCAN without reading full history; NULL means no gap since
    -- BUZZ_V1_HUMAN_UNREAD_SINCE. `person_checked_at` is the fill-only
    -- freshness watermark (capped at statement_timestamp() - COMMIT_SKEW_SECONDS)
    -- so idle agent-topped threads do not repeat tag lookups on older
    -- non-attention person replies. No CHECK, as in migration 20261223233913.
    person_id BYTEA,
    person_created_at TIMESTAMPTZ,
    person_received_at TIMESTAMPTZ,
    person_known_from TIMESTAMPTZ,
    person_checked_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, root_id)
);
