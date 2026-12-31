SET LOCAL lock_timeout = '5s';

-- Permanent per-key denial. Acknowledgements belong to one signed decision.
CREATE TABLE agent_key_revocations (
    community_id UUID NOT NULL,
    agent_pubkey BYTEA NOT NULL CHECK (length(agent_pubkey) = 32),
    owner_pubkey BYTEA NOT NULL CHECK (length(owner_pubkey) = 32),
    revocation_event_id BYTEA NOT NULL CHECK (length(revocation_event_id) = 32),
    reason TEXT NOT NULL CHECK (reason IN ('compromised', 'retired')),
    epoch BIGINT NOT NULL CHECK (epoch > 0),
    revoked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    enforced_at TIMESTAMPTZ,
    required_replicas TEXT[] NOT NULL CHECK (cardinality(required_replicas) > 0),
    acknowledged TEXT[] NOT NULL DEFAULT '{}',
    UNIQUE (community_id, epoch),
    PRIMARY KEY (community_id, agent_pubkey),
    CHECK (agent_pubkey <> owner_pubkey),
    CHECK (enforced_at IS NULL OR required_replicas <@ acknowledged)
);
CREATE INDEX idx_agent_key_revocations_pending
    ON agent_key_revocations (community_id, epoch)
    WHERE enforced_at IS NULL;
