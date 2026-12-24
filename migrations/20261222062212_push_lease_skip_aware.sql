-- Only an opted-in generation can skip agents-only messages at match time.
-- Older writers advance generation without touching this column, so they
-- cannot carry the previous installation opt-in into a new lease.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE push_leases
    ADD COLUMN IF NOT EXISTS skip_aware_generation BIGINT;
