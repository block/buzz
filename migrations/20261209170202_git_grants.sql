-- Git grants (kind:9062): an owner delegates Git authority to its agent.
--
-- A grant lives in the community, not in a tag the agent carries, so
-- revoking it bites on the next request. Each row covers one repository
-- (repo_owner, repo_id) or, with both NULL, every repository in the
-- community. Its level is a ceiling: at use it never exceeds the owner's
-- current role in the repository. expires_at NULL is unbounded, which a
-- community lifetime cap refuses at issue and at use.
--
-- A new table with no rows: nothing to backfill, and the deployed relay
-- never reads it.
SET LOCAL lock_timeout = '5s';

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

CREATE INDEX idx_git_grants_agent
    ON git_grants (community_id, agent_pubkey)
    WHERE revoked_at IS NULL;

CREATE INDEX idx_git_grants_repo
    ON git_grants (community_id, repo_owner, repo_id)
    WHERE revoked_at IS NULL;
