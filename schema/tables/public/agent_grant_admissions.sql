-- Admission metadata for the current NIP-FI-admitted active grant at an address.
CREATE TABLE agent_grant_admissions (
    community_id UUID NOT NULL,
    event_id BYTEA NOT NULL CHECK (length(event_id) = 32),
    owner BYTEA NOT NULL CHECK (length(owner) = 32),
    d_tag TEXT NOT NULL,
    issuer TEXT NOT NULL CHECK (length(issuer) BETWEEN 1 AND 2048),
    iat_secs BIGINT NOT NULL,
    iat_nanos INTEGER NOT NULL CHECK (iat_nanos >= 0 AND iat_nanos < 1000000000),
    admitted_at_secs BIGINT NOT NULL,
    admitted_at_nanos INTEGER NOT NULL CHECK (admitted_at_nanos >= 0 AND admitted_at_nanos < 1000000000),
    virtual_grant_generation BIGINT,
    disabled BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (community_id, event_id),
    UNIQUE (community_id, owner, d_tag)
);
CREATE INDEX idx_agent_grant_admissions_issuer_owner
    ON agent_grant_admissions (issuer, owner) WHERE NOT disabled;
CREATE INDEX idx_agent_grant_admissions_active_virtual_grant
    ON agent_grant_admissions (community_id, event_id) WHERE NOT disabled AND virtual_grant_generation IS NOT NULL;
