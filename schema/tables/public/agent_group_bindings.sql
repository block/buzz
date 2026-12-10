-- ── Agent group bindings ──────────────────────────────────────────────────────
-- The relay's record of a role (`admin` or `use`) that an agent's NIP-OA owner
-- (`users.agent_owner_pubkey`) delegated to a group (NIP-OA, "Delegation").
-- `creator_pubkey` signed the kind:24246 request, so it is the agent's recorded
-- owner: the person who runs a personal agent, or an agent host's owner key,
-- not the person who asked the host for the agent. `state` moves to
-- `suspended` when the group is archived, back to `active` when it is
-- restored, and to `retired` when the group is deleted or the owner retires
-- the binding. Each change increments `rev` and replaces the kind:39011
-- receipt. An agent holds at most one binding per role that is not retired;
-- retired rows stay for audit.

CREATE TABLE agent_group_bindings (
    community_id     UUID        NOT NULL,
    binding_id       UUID        NOT NULL DEFAULT gen_random_uuid(),
    agent_pubkey     BYTEA       NOT NULL CHECK (length(agent_pubkey) = 32),
    role             TEXT        NOT NULL CHECK (role IN ('admin', 'use')),
    group_channel_id UUID        NOT NULL,
    state            TEXT        NOT NULL
        CHECK (state IN ('active', 'suspended', 'retired')),
    rev              INTEGER     NOT NULL DEFAULT 1 CHECK (rev > 0),
    creator_pubkey   BYTEA       NOT NULL CHECK (length(creator_pubkey) = 32),
    request_event_id BYTEA       NOT NULL CHECK (length(request_event_id) = 32),
    ref              TEXT        CHECK (length(ref) BETWEEN 1 AND 256),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (community_id, binding_id)
);

CREATE UNIQUE INDEX agent_group_bindings_role_idx
    ON agent_group_bindings (community_id, agent_pubkey, role)
    WHERE state <> 'retired';

CREATE INDEX agent_group_bindings_group_idx
    ON agent_group_bindings (community_id, group_channel_id);
