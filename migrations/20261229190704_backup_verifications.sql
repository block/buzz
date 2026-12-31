-- Verify results for `buzz-admin backup` folders (docs/backups.md), and the
-- operator requests that asked for them. Results live in Postgres so a
-- restore rolls them back with everything else. Additive: no existing reader
-- or writer touches these tables.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE IF NOT EXISTS backup_verifications (
    backup_id TEXT PRIMARY KEY CHECK (backup_id ~ '^[0-9]{8}T[0-9]{6}Z$'),
    state TEXT NOT NULL CHECK (state IN ('running', 'passed', 'failed')),
    request_id UUID NOT NULL,
    generation BIGINT NOT NULL DEFAULT 0,
    claim_until TIMESTAMPTZ,
    started_at TIMESTAMPTZ NOT NULL,
    finished_at TIMESTAMPTZ,
    findings JSONB NOT NULL DEFAULT '[]'::jsonb,
    truncated BOOLEAN NOT NULL DEFAULT false,
    error TEXT CHECK (length(error) <= 512)
);

CREATE INDEX IF NOT EXISTS idx_backup_verifications_running
    ON backup_verifications (claim_until) WHERE state = 'running';

CREATE TABLE IF NOT EXISTS backup_verify_requests (
    request_id UUID PRIMARY KEY,
    backup_id TEXT NOT NULL CHECK (length(backup_id) >= 1 AND length(backup_id) <= 64),
    actor_pubkey BYTEA NOT NULL CHECK (length(actor_pubkey) = 32),
    outcome TEXT NOT NULL CHECK (outcome IN ('started', 'backup_not_found', 'backup_verify_running')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('backup_verifications', 'Deployment-wide backup verify results'),
       ('backup_verify_requests', 'Deployment-wide operator backup verify requests')
ON CONFLICT DO NOTHING;
