-- Separate one-time NIP-RS carryover unread markers from manual "Mark as
-- unread" flags on personal_read_frontiers (see docs/buzz-v1-activity.md).
-- Expand only: one nullable column with no default and no CHECK, so the table
-- is not rewritten. No trigger, function, foreign key, index or backfill.
-- The previous release never reads or writes this column.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- When carry_unread flagged this scope unread. Distinct from marked_unread
-- (explicit Mark as unread): carried thread marks expire with the 30-day
-- activity window instead of pinning threads indefinitely, and operator
-- cleanup can clear carried_unread_at without ever touching marked_unread.
-- Cleared by mark_through and superseded by mark_unread.
ALTER TABLE personal_read_frontiers
    ADD COLUMN carried_unread_at TIMESTAMPTZ;
