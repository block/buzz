-- Per-message read state, and the one-time carryover of NIP-RS unread state,
-- for /buzz/v1. See docs/buzz-v1-activity.md. Expand only: two nullable
-- columns with no default, so neither table is rewritten.
-- No trigger, function, foreign key, index or backfill. The previous release
-- never reads or writes it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';
-- personal_read_accounts first and the busy event_mentions last, as in 0118,
-- so a wait on an account row never holds event_mentions locked.

-- When the person first marked or flagged unread: no mark or unread yet
-- leaves it NULL, and a set_state of any kind leaves it open. From then on a
-- carryover changes nothing, so a late retry cannot undo what they did. NULL:
-- the carryover is still open.
ALTER TABLE personal_read_accounts ADD COLUMN carry_closed_at TIMESTAMPTZ;

-- When the tagged person read this mention on its own, without reading the
-- channel timeline or thread it is in. NULL: follows the read position.
ALTER TABLE event_mentions ADD COLUMN read_at TIMESTAMPTZ;
