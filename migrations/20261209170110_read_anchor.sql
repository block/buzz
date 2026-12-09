-- The message "mark unread from here" named, for /buzz/v1's read anchor (see
-- docs/buzz-v1-activity.md). Expand only: two nullable columns with no
-- default, so the table is not rewritten. No CHECK: adding one validates every
-- existing row under the ACCESS EXCLUSIVE lock (docs/database.md Rule 6); the
-- id column only ever gets a 32-byte event id.
-- No trigger, function, foreign key, index or backfill. The previous release
-- never reads or writes them.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- The message the last "mark unread from here" that moved the read position
-- back named, and the position it moved it to. Never cleared: a read shows the
-- message only while the position is still that one and has no
-- through_message_id, so any later move, by this build or an older one, hides
-- it. NULL: no such message.
ALTER TABLE personal_read_frontiers
    ADD COLUMN unread_from_message_id BYTEA,
    ADD COLUMN unread_from_at TIMESTAMPTZ;
