-- Git grants (migration 0114): see migrations/0114_git_grants.sql.
CREATE TABLE git_grants (
    community_id     UUID NOT NULL,
    grant_event_id   TEXT NOT NULL,
    owner_pubkey     BYTEA NOT NULL,
    agent_pubkey     BYTEA NOT NULL,
    repo_owner       TEXT,
    repo_id          TEXT,
    level            TEXT NOT NULL CHECK (level IN ('read', 'push', 'manage')),
    created_at       TIMESTAMPTZ NOT NULL,
    expires_at       TIMESTAMPTZ,
    revoked_at       TIMESTAMPTZ,
    revoked_by       BYTEA,
    revoke_event_id  TEXT,
    PRIMARY KEY (community_id, grant_event_id),
    CHECK ((repo_owner IS NULL) = (repo_id IS NULL))
);
CREATE INDEX idx_git_grants_agent ON git_grants (community_id, agent_pubkey) WHERE revoked_at IS NULL;
CREATE INDEX idx_git_grants_repo ON git_grants (community_id, repo_owner, repo_id) WHERE revoked_at IS NULL;
