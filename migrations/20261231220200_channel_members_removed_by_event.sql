-- The id of the membership authority's list (NIP-MA) that removed this member,
-- so a relay can tell a key the current list removed from one removed by an
-- earlier list: only the first reads the current list. NULL for every other
-- removal and for every active row. Nullable with no default, so this is a
-- metadata-only change and existing rows need no backfill. Older relays never
-- write or read it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channel_members ADD COLUMN IF NOT EXISTS removed_by_event BYTEA;
