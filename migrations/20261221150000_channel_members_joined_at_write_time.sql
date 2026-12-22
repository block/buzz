-- A first join is stamped when its row is written, not when its transaction
-- began. `joined_at` defaulted to now(), the transaction start, so an add that
-- waited on the channel's membership lock was dated before a message the relay
-- received during the wait, and group mentions (`buzz-mentionable-groups`)
-- counted that message for the new member. clock_timestamp() dates the row at
-- the insert, as `sync_modified_at` and a rejoin's `member_since` already are.
-- Expand phase: changing a default rewrites no rows and touches no existing
-- one. Every writer, including a relay that predates this, takes the new
-- default, and a rollback only loses the later stamp.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

ALTER TABLE channel_members ALTER COLUMN joined_at SET DEFAULT clock_timestamp();
