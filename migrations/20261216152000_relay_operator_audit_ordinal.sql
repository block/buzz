-- Expand step (docs/database.md Rule 5): give relay_operator_audit an explicit
-- per-target chronology column so the identity column `seq` stops being the
-- ordering authority. The relay writes `target_ordinal` under the per-target
-- advisory lock it already holds for every roster mutation: one more than the
-- number of audit rows the target already has. Rows written before this
-- migration, and rows an older relay writes during a rollout, keep a NULL
-- ordinal and still count towards the next one. Readers keep `ORDER BY seq`
-- while older writers may run: an older relay can write a NULL-ordinal row
-- between two numbered ones, so the ordinal alone is not yet a complete
-- order. The change that drops `seq` first backfills missing ordinals by each
-- target's `seq` rank.
--
-- Nothing here rewrites existing rows (migrations must not backfill), and no
-- existing statement changes meaning, so an older relay keeps working. The
-- table holds one row per roster mutation, so the budgets below are generous;
-- they only fail the attempt instead of queueing behind a writer.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

ALTER TABLE relay_operator_audit
    ADD COLUMN IF NOT EXISTS target_ordinal BIGINT;

-- A writer that skipped the per-target lock would count the same rows as a
-- concurrent writer and assign the same ordinal. The partial unique index turns
-- that into a failed mutation instead of an ambiguous trail. Operators who
-- apply schema out of band can build it concurrently first; an existing index
-- is accepted only when it is valid and has exactly this definition, so a
-- failed concurrent build cannot leave the invariant unenforced.
DO $$
BEGIN
    IF to_regclass('public.idx_relay_operator_audit_target_ordinal') IS NULL THEN
        CREATE UNIQUE INDEX idx_relay_operator_audit_target_ordinal
            ON public.relay_operator_audit (target_pubkey, target_ordinal)
            WHERE target_ordinal IS NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index
        WHERE indexrelid = to_regclass('public.idx_relay_operator_audit_target_ordinal')
          AND indisvalid AND indisready AND indislive
          AND pg_get_indexdef(indexrelid) =
              'CREATE UNIQUE INDEX idx_relay_operator_audit_target_ordinal ON public.relay_operator_audit USING btree (target_pubkey, target_ordinal) WHERE (target_ordinal IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'idx_relay_operator_audit_target_ordinal invalid or wrong definition';
    END IF;
END $$;
