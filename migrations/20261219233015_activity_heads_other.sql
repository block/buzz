-- The newest message of a conversation or thread by anyone other than its
-- head's author, for /buzz/v1's unread (see docs/buzz-v1-activity.md). The
-- head decides unread for everyone but its author; this decides it for them.
-- Expand only: nullable columns with no default, so neither table is
-- rewritten. No CHECK: adding one validates every existing row under the
-- ACCESS EXCLUSIVE lock (docs/database.md Rule 6); the id column only ever
-- gets a 32-byte event id.
-- No trigger, function, foreign key, index or backfill. The previous release
-- never reads or writes them. NULL: not known, or no such message; a read
-- then takes the author as having read the row, as the previous release does.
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
