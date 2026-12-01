-- Relay-side, signed, time-bounded Git repository grants.
--
-- Grants live in authoritative community state rather than offline NIP-OA tags:
--   - scoped to (community_id, repo_owner, repo_id) — no wildcard, no cross-community replay
--   - mandatory expires_at — no unbounded forever grants
--   - revocable immediately by either the granting owner or a repo admin
--   - visible to repo members/admins via the git_grants query
--   - serialized against lands and reads via git_repo_names authority locks
SET LOCAL lock_timeout = '5s';

CREATE TABLE git_repo_grants (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    community_id UUID NOT NULL,
    repo_owner TEXT NOT NULL,
    repo_id TEXT NOT NULL,
    owner_pubkey BYTEA NOT NULL,
    agent_pubkey BYTEA NOT NULL,
    level TEXT NOT NULL CHECK (level IN ('read', 'push', 'manage')),
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    revoked_at TIMESTAMPTZ,
    revoked_by BYTEA,
    grant_event_id TEXT NOT NULL,
    revoke_event_id TEXT
);

CREATE INDEX idx_git_repo_grants_active
    ON git_repo_grants (community_id, repo_owner, repo_id, agent_pubkey, owner_pubkey)
    WHERE revoked_at IS NULL;

CREATE UNIQUE INDEX idx_git_repo_grants_event_id
    ON git_repo_grants (community_id, grant_event_id);
