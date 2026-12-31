-- One row per operator verify request ID, including refusals, so a retry
-- replays the original answer.
CREATE TABLE backup_verify_requests (
    request_id UUID PRIMARY KEY,
    backup_id TEXT NOT NULL CHECK (length(backup_id) >= 1 AND length(backup_id) <= 64),
    actor_pubkey BYTEA NOT NULL CHECK (length(actor_pubkey) = 32),
    outcome TEXT NOT NULL CHECK (outcome IN ('started', 'backup_not_found', 'backup_verify_running')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
