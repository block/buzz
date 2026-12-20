-- The newest message in a channel or thread by anyone other than its head's
-- author, for /buzz/v1's unread (see docs/buzz-v1-activity.md). The head
-- decides unread for everyone else; this decides it for the head's author.
-- Expand only: nullable columns with no default, so neither table is
-- rewritten. No CHECK: adding one validates every existing row under the
-- ACCESS EXCLUSIVE lock (docs/database.md Rule 6), and only 32-byte event ids
-- are written to other_id.
-- No trigger, function, foreign key, index or backfill. The previous release
-- never reads or writes these columns. NULL means none or not known: the row is
-- then read for the head's author, as in the previous release.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channel_heads
    ADD COLUMN other_id BYTEA,
    ADD COLUMN other_created_at TIMESTAMPTZ,
    ADD COLUMN other_received_at TIMESTAMPTZ;

ALTER TABLE thread_heads
    ADD COLUMN other_id BYTEA,
    ADD COLUMN other_created_at TIMESTAMPTZ,
    ADD COLUMN other_received_at TIMESTAMPTZ;
