-- Verify result per backup folder (docs/backups.md). A running row is
-- queued while claim_until is null or past; a verifier claims it by bumping
-- generation, and completes only while that generation still holds.
CREATE TABLE backup_verifications (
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

CREATE INDEX idx_backup_verifications_running
    ON backup_verifications (claim_until) WHERE state = 'running';
