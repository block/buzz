-- A worker can lose its claim before it has a gateway result. Keep those
-- losses separate from transport retries, including across relay restarts.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE push_wake_outbox
    ADD COLUMN IF NOT EXISTS stalled_claims INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS dispatch_claim UUID,
    -- Only new workers can distinguish interrupted dispatches from retries.
    ADD COLUMN IF NOT EXISTS unconfirmed_dispatches INTEGER NOT NULL DEFAULT 0;

-- A partial match may retry only the outstanding installation generations.
ALTER TABLE push_match_queue ADD COLUMN IF NOT EXISTS retry_targets BYTEA[];
