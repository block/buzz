SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

-- Only the last attempt needs a separate deadline for explicit deletion.
ALTER TABLE push_match_queue ADD COLUMN IF NOT EXISTS content_hold_until TIMESTAMPTZ;
