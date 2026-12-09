-- Audit of operator controls on durable data backfills (docs/data-backfills.md).
-- Append-only; written with the transition it records.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE IF NOT EXISTS backfill_audit (
    seq BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    request_id UUID NOT NULL,
    backfill_id TEXT NOT NULL CHECK (length(backfill_id) >= 1 AND length(backfill_id) <= 128),
    action TEXT NOT NULL CHECK (action IN ('start', 'pause', 'resume', 'retry', 'validate')),
    actor_pubkey BYTEA NOT NULL CHECK (length(actor_pubkey) = 32),
    outcome TEXT NOT NULL
        CHECK (outcome IN ('applied', 'unchanged', 'conflict', 'missing', 'failed',
                           'success', 'failure', 'current_state', 'reused')),
    prior_state TEXT CHECK (prior_state IN ('pending', 'running', 'paused', 'blocked', 'failed', 'validating', 'completed')),
    resulting_state TEXT CHECK (resulting_state IN ('pending', 'running', 'paused', 'blocked', 'failed', 'validating', 'completed')),
    generation BIGINT,
    detail TEXT CHECK (length(detail) <= 512),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_backfill_audit_settled_request
    ON backfill_audit (request_id) WHERE outcome NOT IN ('current_state', 'reused');

CREATE INDEX IF NOT EXISTS idx_backfill_audit_request
    ON backfill_audit (request_id);

CREATE INDEX IF NOT EXISTS idx_backfill_audit_backfill
    ON backfill_audit (backfill_id, seq);

INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('backfill_audit', 'Deployment-wide audit of operator backfill controls')
ON CONFLICT DO NOTHING;
