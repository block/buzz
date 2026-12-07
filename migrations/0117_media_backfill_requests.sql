SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE media_backfill_requests (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    source TEXT NOT NULL,
    cutoff TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    last_days INTEGER CHECK (last_days > 0),
    key_marker TEXT,
    version_marker TEXT,
    batches BIGINT NOT NULL DEFAULT 0,
    examined BIGINT NOT NULL DEFAULT 0,
    inserted BIGINT NOT NULL DEFAULT 0,
    completed BOOLEAN NOT NULL DEFAULT false,
    last_error TEXT
);

INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('media_backfill_requests', 'Operator progress for the upload record import')
ON CONFLICT DO NOTHING;
