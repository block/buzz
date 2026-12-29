-- When a member's current membership began, for group mentions
-- (`buzz-mentionable-groups`): a group mention counts for a reader only if the
-- relay received it while the reader was a member. `joined_at` keeps the first
-- join across leave and rejoin, so a rejoin stamps this column instead; the
-- current start is COALESCE(member_since, joined_at). Rows that never rejoined
-- stay NULL, and so do rejoins from before this column existed: they fall
-- back to their first join.
-- Expand phase: a nullable column with no default rewrites no rows, and a
-- relay that predates it names its columns and ignores this one.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

ALTER TABLE channel_members ADD COLUMN IF NOT EXISTS member_since TIMESTAMPTZ;
