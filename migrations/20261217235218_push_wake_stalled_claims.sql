-- A worker can lose its claim before it has a gateway result. Keep those
-- losses separate from transport retries, including across relay restarts.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE push_wake_outbox
    ADD COLUMN IF NOT EXISTS stalled_claims INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS dispatch_claim UUID;
