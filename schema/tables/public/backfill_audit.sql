-- Operator controls on durable data backfills (docs/data-backfills.md): one
-- row per audited attempt. Append-only; written in the same transaction as
-- the transition it records. `seq` is the only order key. A request ID has at
-- most one settled row; `current_state` rows record an attempt without a
-- result, and `reused` rows record a refused reuse of a request ID.
CREATE TABLE backfill_audit (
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

CREATE UNIQUE INDEX idx_backfill_audit_settled_request
    ON backfill_audit (request_id) WHERE outcome NOT IN ('current_state', 'reused');

CREATE INDEX idx_backfill_audit_request
    ON backfill_audit (request_id);

CREATE INDEX idx_backfill_audit_backfill
    ON backfill_audit (backfill_id, seq);
