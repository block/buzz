-- Whether an earlier attempt of a matcher job finished its ordinary pass: every
-- lease that does not wait on a group mention, even when none matched. A job
-- whose group member read failed is retried for the opted-in leases alone, so
-- the retry never re-matches the rest (a mute lifted between attempts must not
-- wake a phone for the earlier message). Rows keep NULL until a retry sets it.
-- Expand phase: a nullable column with no default rewrites no rows. A relay
-- that predates it names its columns and ignores it, and matches the whole job
-- again on a retry, which the outbox dedupes.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

ALTER TABLE push_match_queue ADD COLUMN IF NOT EXISTS ordinary_done BOOLEAN;
