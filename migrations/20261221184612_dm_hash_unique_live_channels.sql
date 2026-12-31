-- Scope the DM idempotency index to live channels.
--
-- `soft_delete_channel` sets `deleted_at` and leaves `participant_hash` in
-- place, while `find_dm_in` looks DMs up with `deleted_at IS NULL`. Reopening
-- the same participant set after a delete therefore finds nothing, inserts a
-- new row, and violates `idx_channels_dm_hash` on the deleted row. The pair
-- can never open a DM again. The replacement, `idx_channels_dm_hash_live`,
-- ignores deleted rows, so no data is touched.
--
-- Expand, then cleanup, in one migration: the new index is built and verified
-- first, and only then is the old one dropped, so `channels` always keeps a
-- uniqueness guarantee for live DMs. The new index is strictly weaker than
-- the old one (a subset of rows), and the relay branches on SQLSTATE 23505
-- only, never on the index name, so a relay of the previous release keeps
-- working against the migrated database. The drop takes ACCESS EXCLUSIVE on
-- `channels` for an instant; the budgets below fail this migration rather
-- than queue relay traffic behind it.
--
-- Rollout: a deployment that applies migrations out of band and cannot afford
-- the inline build does this on the primary:
--   1. Run the CREATE INDEX CONCURRENTLY below. It does not block writes.
--   2. Check that the index is valid (pg_index.indisvalid). If the build
--      failed, DROP INDEX CONCURRENTLY it and run step 1 again.
--   3. Apply this migration. It verifies the prebuild, then drops the old
--      index inside its budgets. To keep that drop out of the migration, drop
--      idx_channels_dm_hash by hand with DROP INDEX CONCURRENTLY once step 2
--      has passed; the migration then only verifies the new index.
-- With BUZZ_AUTO_MIGRATE on, nothing is prebuilt, so this migration builds
-- the index inline under the budgets below, as 0049 does (docs/database.md
-- Rule 6). CONCURRENTLY cannot run here: sqlx runs each migration in a
-- transaction.
--   CREATE UNIQUE INDEX CONCURRENTLY idx_channels_dm_hash_live
--       ON public.channels (community_id, participant_hash)
--       WHERE participant_hash IS NOT NULL AND deleted_at IS NULL;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';
-- pg_get_indexdef qualifies names when `public` is not on the search_path;
-- pin it so the exact compare holds.
SET LOCAL search_path = public, pg_catalog;
-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it; a failed concurrent build must never count as success, and the
-- old index stays until the new one is proven.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_dm_hash_live') IS NULL THEN
        CREATE UNIQUE INDEX idx_channels_dm_hash_live
            ON public.channels (community_id, participant_hash)
            WHERE participant_hash IS NOT NULL AND deleted_at IS NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_channels_dm_hash_live'
          AND i.indisvalid AND i.indisready AND i.indislive AND i.indisunique
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE UNIQUE INDEX idx_channels_dm_hash_live ON public.channels USING btree (community_id, participant_hash) WHERE ((participant_hash IS NOT NULL) AND (deleted_at IS NULL))'
    ) THEN
        RAISE EXCEPTION 'Migration 20261221184612 stopped: idx_channels_dm_hash_live is invalid or has a different definition. Drop it, build it again (see the comment at the top of this migration), then migrate again.';
    END IF;

    DROP INDEX IF EXISTS public.idx_channels_dm_hash;
END $$;
