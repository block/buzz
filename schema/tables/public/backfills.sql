-- Durable data backfills (docs/data-backfills.md): one row per stable ID.
CREATE TABLE backfills (
    id TEXT PRIMARY KEY CHECK (length(id) >= 1 AND length(id) <= 128),
    description TEXT NOT NULL CHECK (length(description) <= 512),
    state TEXT NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'running', 'paused', 'blocked', 'failed', 'validating', 'completed')),
    upper_bound JSONB,
    checkpoint JSONB,
    generation BIGINT NOT NULL DEFAULT 0,
    claim_owner TEXT CHECK (length(claim_owner) <= 128),
    claim_until TIMESTAMPTZ,
    attempts INTEGER NOT NULL DEFAULT 0,
    retry_at TIMESTAMPTZ,
    batches BIGINT NOT NULL DEFAULT 0,
    items BIGINT NOT NULL DEFAULT 0,
    last_error TEXT CHECK (length(last_error) <= 512),
    validation_checkpoint JSONB,
    validation_outcome TEXT CHECK (validation_outcome IN ('success', 'failure')),
    validation_detail TEXT CHECK (length(validation_detail) <= 512),
    validated_at TIMESTAMPTZ,
    registered_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    started_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);
