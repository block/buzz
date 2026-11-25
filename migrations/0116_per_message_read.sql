-- Per-message read state for /buzz/v1. See docs/buzz-v1-activity.md. Expand
-- only: one nullable column with no default, so the table is not rewritten.
-- No trigger, function, foreign key, index or backfill. The previous release
-- never reads or writes it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- When the tagged person read this mention on its own, without reading the
-- channel timeline or thread it is in. NULL: follows the read position.
ALTER TABLE event_mentions ADD COLUMN read_at TIMESTAMPTZ;
