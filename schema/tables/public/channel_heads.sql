-- One shared row per conversation for GET /buzz/v1/me/activity: its newest
-- top-level message. A cache of the event log that a read verifies and
-- rebuilds. See docs/buzz-v1-activity.md.
CREATE TABLE channel_heads (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    head_id BYTEA CHECK (octet_length(head_id) = 32),
    -- Author time, for display and the partition-pruned join to the event.
    head_created_at TIMESTAMPTZ,
    -- Relay arrival: the sort key, and what channel unread compares with the
    -- read position.
    head_received_at TIMESTAMPTZ,
    head_pubkey BYTEA CHECK (octet_length(head_pubkey) = 32),
    head_text TEXT,
    head_edit_at TIMESTAMPTZ,
    head_edit_id BYTEA CHECK (octet_length(head_edit_id) = 32),
    -- Author time of the newest stored event the row accounts for. NULL until
    -- the on-read fill has merged the channel's stored history.
    seen_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL,
    -- The newest top-level message by anyone other than the head's author: its
    -- id, author time and relay arrival. It decides unread for that author.
    -- NULL: none, or not known. No CHECK, as in migration 20261219233015.
    other_id BYTEA,
    other_created_at TIMESTAMPTZ,
    other_received_at TIMESTAMPTZ,
    -- The newest attention-earning top-level message by a person (an author
    -- with no users.agent_owner_pubkey): its id, author time and relay
    -- arrival. `person_known_from` is the bounded scan floor when a repair
    -- rebuild hit FILL_SCAN without reading full history; NULL means no gap
    -- since BUZZ_V1_HUMAN_UNREAD_SINCE. `person_checked_at` is the fill-only
    -- freshness watermark (capped at statement_timestamp() - COMMIT_SKEW_SECONDS)
    -- so idle agent-topped channels do not repeat thread/tag lookups on older
    -- non-timeline person replies. No CHECK, as in migration 20261223233913.
    person_id BYTEA,
    person_created_at TIMESTAMPTZ,
    person_received_at TIMESTAMPTZ,
    person_known_from TIMESTAMPTZ,
    person_checked_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, channel_id)
);
