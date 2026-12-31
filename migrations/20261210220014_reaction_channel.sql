-- A reaction row carries the channel of the event it reacts to, or the home
-- channel (the all-zero UUID) when that event has no channel. Nullable column
-- that older relays never write or read; a later backfill fills old rows.
-- Metadata-only change: it locks the table only for the catalog update.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE reactions ADD COLUMN channel_id UUID;
