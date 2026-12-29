-- Due order per matcher stage, in one index. The ordinary stage claims jobs
-- that are not yet handed off (ordinary_done NULL or false) and the group stage
-- claims handed-off jobs (ordinary_done = true); both claims filter on
-- COALESCE(ordinary_done, false) and order by (next_attempt_at, created_at).
-- Leading with that expression lets each claim read only its own stage's due
-- rows in order, so a group backlog costs the ordinary claim nothing, and the
-- other way round. No `state` in the key: a claim also takes expired leases
-- (state = 'matching'), and those rows sit in the same due range.
-- Additive: push_match_queue_due and push_match_queue_recovery stay for relays
-- that predate the split, and a later contract migration drops them once no
-- such relay is deployed.
-- The queue is short-lived work, so this builds inline under the budgets below
-- (docs/database.md Rule 6). Operators who apply migrations out of band and
-- want no write pause during a large backlog can prebuild concurrently:
--   CREATE INDEX CONCURRENTLY push_match_queue_due_stage
--       ON public.push_match_queue (COALESCE(ordinary_done, false), next_attempt_at, created_at);
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.push_match_queue_due_stage') IS NULL THEN
        CREATE INDEX push_match_queue_due_stage
            ON public.push_match_queue (COALESCE(ordinary_done, false), next_attempt_at, created_at);
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public'
          AND c.relname = 'push_match_queue_due_stage'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX push_match_queue_due_stage ON public.push_match_queue USING btree (COALESCE(ordinary_done, false), next_attempt_at, created_at)'
    ) THEN
        RAISE EXCEPTION 'Migration 20261222004816 stopped: push_match_queue_due_stage is invalid or has a different definition; rebuild it with the CREATE INDEX CONCURRENTLY statement in this file';
    END IF;
END $$;
