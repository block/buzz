-- Check that reactions can take a NOT NULL channel contract.
--
-- The contract migrations (a NOT VALID check, then VALIDATE, then SET NOT
-- NULL) check every row of reactions, in every community. They are ready to
-- run when the reaction.channel.v1 backfill is `completed` and no reaction
-- anywhere still stores NULL. The backfill row alone is not enough: a row
-- written by a relay that still stores NULL after the backfill captured its
-- bound is outside it. A NULL scan alone is not enough either: only
-- `completed` shows the backfill's own validation passed.
--
--   psql -X -A -t -q -v ON_ERROR_STOP=1 -f scripts/maintenance/check-reaction-channel-ready.sql
--
-- It prints one line, "state|null_reactions", where state is the backfill's
-- lifecycle state ("missing" when the relay has not registered it). The check
-- passes, and the migration is safe to run, only when the line is
-- "completed|0". Otherwise it exits with an error. It writes nothing. One
-- read-only snapshot holds the printed line and the check, so they agree.
\set ON_ERROR_STOP on

BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;

SELECT
    coalesce((SELECT state FROM backfills WHERE id = 'reaction.channel.v1'), 'missing')
    || '|' || (SELECT count(*) FROM reactions WHERE channel_id IS NULL);

DO $check$
BEGIN
    IF coalesce((SELECT state FROM backfills WHERE id = 'reaction.channel.v1'), 'missing')
           <> 'completed'
       OR EXISTS (SELECT 1 FROM reactions WHERE channel_id IS NULL) THEN
        RAISE EXCEPTION 'the reaction.channel.v1 backfill is not completed, or reactions still store a NULL channel_id: start or finish the backfill, and finish or abort any community deletion it is waiting for, then run this check again';
    END IF;
END
$check$;

COMMIT;
