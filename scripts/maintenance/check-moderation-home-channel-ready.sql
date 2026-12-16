-- Check that the moderation tables can take the NOT NULL contract.
--
-- The contract migrations (the NOT VALID checks, then VALIDATE, then SET NOT
-- NULL) check every row of moderation_reports and moderation_actions, in every
-- community. They are ready to run when the moderation.home_channel.v1
-- backfill is `completed` and no row anywhere still stores NULL. The backfill
-- row alone is not enough: a row written by a relay that still stores NULL
-- after the backfill captured its bound is outside it. A NULL scan alone is
-- not enough either: only `completed` shows the backfill's own validation
-- passed.
--
--   psql -X -A -t -q -v ON_ERROR_STOP=1 -f scripts/maintenance/check-moderation-home-channel-ready.sql
--
-- It prints one line, "state|null_reports|null_actions", where state is the
-- backfill's lifecycle state ("missing" when the relay has not registered
-- it). The check passes, and the migration is safe to run, only when the line
-- is "completed|0|0". Otherwise it exits with an error. It writes nothing.
-- One read-only snapshot holds the printed line and the check, so they agree.
\set ON_ERROR_STOP on

BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;

SELECT
    coalesce((SELECT state FROM backfills WHERE id = 'moderation.home_channel.v1'), 'missing')
    || '|' || (SELECT count(*) FROM moderation_reports WHERE channel_id IS NULL)
    || '|' || (SELECT count(*) FROM moderation_actions WHERE channel_id IS NULL);

DO $check$
BEGIN
    IF coalesce((SELECT state FROM backfills WHERE id = 'moderation.home_channel.v1'), 'missing')
           <> 'completed'
       OR EXISTS (SELECT 1 FROM moderation_reports WHERE channel_id IS NULL)
       OR EXISTS (SELECT 1 FROM moderation_actions WHERE channel_id IS NULL) THEN
        RAISE EXCEPTION 'the moderation.home_channel.v1 backfill is not completed, or moderation rows still store a NULL channel_id: start or finish the backfill, and finish or abort any community deletion it is waiting for, then run this check again';
    END IF;
END
$check$;

COMMIT;
