SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE media_backfill_requests (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    source TEXT NOT NULL,
    cutoff TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    last_days INTEGER CHECK (last_days > 0),
    st_date DATE,
    end_date DATE,
    CHECK (st_date <= end_date),
    CHECK (last_days IS NULL OR (st_date IS NULL AND end_date IS NULL)),
    key_marker TEXT,
    version_marker TEXT,
    last_object_key TEXT,
    batches BIGINT NOT NULL DEFAULT 0,
    examined BIGINT NOT NULL DEFAULT 0,
    inserted BIGINT NOT NULL DEFAULT 0,
    skipped_failed_receipts BIGINT NOT NULL DEFAULT 0,
    skipped_unknown_keys BIGINT NOT NULL DEFAULT 0,
    skipped_community_entries BIGINT NOT NULL DEFAULT 0,
    last_skipped_community UUID,
    cursor_anchor TEXT[],
    completed BOOLEAN NOT NULL DEFAULT false,
    last_error TEXT
);

INSERT INTO _operator_global_tables (table_name, reason)
VALUES ('media_backfill_requests', 'Operator progress for the upload record import')
ON CONFLICT DO NOTHING;
