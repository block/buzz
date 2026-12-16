-- Check that the workflow tables can take a NOT NULL channel contract.
--
-- The contract migrations (a NOT VALID check, then VALIDATE, then SET NOT
-- NULL) check every row of workflows, workflow_runs, workflow_approvals and
-- scheduled_workflow_fires, in every community. They are ready to run when the
-- workflow.home_channel.v1 backfill is `completed` and no row anywhere still
-- stores NULL. The backfill row alone is not enough: a row written by a relay
-- that still stores NULL after the backfill captured its bound is outside it. A
-- NULL scan alone is not enough either: only `completed` shows the backfill's
-- own validation passed.
--
--   psql -X -A -t -q -v ON_ERROR_STOP=1 -f scripts/maintenance/check-workflow-home-channel-ready.sql
--
-- It prints one line, "state|null_workflows|null_runs|null_approvals|null_fires",
-- where state is the backfill's lifecycle state ("missing" when the relay has
-- not registered it). The check passes, and the migration is safe to run, only
-- when the line is "completed|0|0|0|0". Otherwise it exits with an error. It
-- writes nothing. One read-only snapshot holds the printed line and the check,
-- so they agree.
\set ON_ERROR_STOP on

BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;

SELECT
    coalesce((SELECT state FROM backfills WHERE id = 'workflow.home_channel.v1'), 'missing')
    || '|' || (SELECT count(*) FROM workflows WHERE channel_id IS NULL)
    || '|' || (SELECT count(*) FROM workflow_runs WHERE channel_id IS NULL)
    || '|' || (SELECT count(*) FROM workflow_approvals WHERE channel_id IS NULL)
    || '|' || (SELECT count(*) FROM scheduled_workflow_fires WHERE channel_id IS NULL);

DO $check$
BEGIN
    IF coalesce((SELECT state FROM backfills WHERE id = 'workflow.home_channel.v1'), 'missing')
           <> 'completed'
       OR EXISTS (SELECT 1 FROM workflows WHERE channel_id IS NULL)
       OR EXISTS (SELECT 1 FROM workflow_runs WHERE channel_id IS NULL)
       OR EXISTS (SELECT 1 FROM workflow_approvals WHERE channel_id IS NULL)
       OR EXISTS (SELECT 1 FROM scheduled_workflow_fires WHERE channel_id IS NULL) THEN
        RAISE EXCEPTION 'the workflow.home_channel.v1 backfill is not completed, or workflow rows still store a NULL channel_id: start or finish the backfill, and finish or abort any community deletion it is waiting for, then run this check again';
    END IF;
END
$check$;

COMMIT;
