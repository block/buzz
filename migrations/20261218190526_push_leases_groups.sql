-- A lease's opt-in to group mentions (`buzz-push-groups`, docs/buzz-push.md).
-- Its own column, not a key in `subscriptions`: a relay that predates it
-- parses `subscriptions` with unknown fields refused, so a key there would
-- make an older relay fail every job that reaches an opted-in lease after a
-- rollback. An older relay ignores this column and matches the lease
-- literally. It holds the generation the opt-in was written with, and counts
-- only while it equals the lease's `generation`: a lease an older relay
-- rewrites (a higher generation, never an opt-in) drops it. Expand phase: a
-- nullable column rewrites no rows.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

ALTER TABLE push_leases ADD COLUMN IF NOT EXISTS groups_generation BIGINT;
