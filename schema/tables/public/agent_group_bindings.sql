-- ── Agent group bindings ──────────────────────────────────────────────────────
-- The relay's record that ties one agent key to the group that owns it
-- (NIP-OA, "Group ownership"). Written under the community admission lock, so
-- a binding and a personal owner (`users.agent_owner_pubkey`) never both
-- exist for one key. `state` moves to `suspended` when the group is archived
-- or deleted, and back to `active` when it is unarchived. `retired` is
-- reserved. Each change increments `rev` and replaces the kind:39010 receipt.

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
