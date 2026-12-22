-- When a context's state was explicitly set by `set_state` or `set_follow`,
-- so `carry_state` never overwrites a newer mute or unmute made on another
-- device (see docs/buzz-v1-activity.md). Expand only: one nullable column with
-- no default, so the table is not rewritten. No trigger, function, foreign
-- key, CHECK, index or backfill. The previous release never reads or writes it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- When `set_state` or `set_follow` last wrote `state`. NULL: never explicitly
-- set (or set before this migration), so `carry_state` may apply once.
ALTER TABLE personal_read_frontiers
    ADD COLUMN state_set_at TIMESTAMPTZ;
