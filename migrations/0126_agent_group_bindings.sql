-- Agent group bindings: the relay's record that ties one agent key to the
-- group that owns it (NIP-OA, "Group ownership"); see
-- schema/tables/public/agent_group_bindings.sql. A new, empty table that
-- older relays never read or write. It locks no existing object.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE agent_group_bindings (
    community_id     UUID        NOT NULL,
    agent_pubkey     BYTEA       NOT NULL CHECK (length(agent_pubkey) = 32),
    group_channel_id UUID        NOT NULL,
    state            TEXT        NOT NULL
        CHECK (state IN ('active', 'suspended', 'retired')),
    binding_id       UUID        NOT NULL DEFAULT gen_random_uuid(),
    rev              INTEGER     NOT NULL DEFAULT 1 CHECK (rev > 0),
    creator_pubkey   BYTEA       NOT NULL CHECK (length(creator_pubkey) = 32),
    request_event_id BYTEA       NOT NULL CHECK (length(request_event_id) = 32),
    ref              TEXT        CHECK (length(ref) BETWEEN 1 AND 256),
    workload_subject TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (community_id, agent_pubkey)
);
CREATE INDEX agent_group_bindings_group_idx
    ON agent_group_bindings (community_id, group_channel_id);
