-- Index for the artifact-sync recovery marker on channels
-- (channels.artifact_policy_modified_at, added by migration 20261210220015).
-- `artifact_sync_boundary` reads the newest marker over a community's
-- channels once per incremental sync request; the partial index holds only
-- channels whose policy changed, so the read is one probe.
-- Additive and expand-only: the running relay ignores it.
--
-- Rollout: apply 20261210220015 first (the index needs the column), build the index
-- concurrently, then apply this migration, which only verifies it. Every
-- deployment that applies migrations out of band does this on the primary:
--   1. Run the CREATE INDEX CONCURRENTLY below. It does not block writes.
--   2. Check that the index is valid (pg_index.indisvalid). If the build
--      failed, DROP INDEX CONCURRENTLY it and run step 1 again.
--   3. Apply this migration.
-- With BUZZ_AUTO_MIGRATE on, nothing is prebuilt, so this migration builds
-- the index inline under the budgets below, as 0049 does (docs/database.md
-- Rule 6). CONCURRENTLY cannot run here: sqlx runs each migration in a
-- transaction.
--   CREATE INDEX CONCURRENTLY idx_channels_artifact_policy
--       ON public.channels (community_id, artifact_policy_modified_at)
--       WHERE artifact_policy_modified_at IS NOT NULL;
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
-- pg_get_indexdef output depends on the search_path; pin it so the exact
-- compare below holds.
SET LOCAL search_path = public, pg_catalog;

-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_artifact_policy') IS NULL THEN
        CREATE INDEX idx_channels_artifact_policy
            ON public.channels (community_id, artifact_policy_modified_at)
            WHERE artifact_policy_modified_at IS NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_channels_artifact_policy'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX idx_channels_artifact_policy ON public.channels USING btree (community_id, artifact_policy_modified_at) WHERE (artifact_policy_modified_at IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'Migration 20261210220016 stopped: idx_channels_artifact_policy is invalid or has a different definition. Drop it, build it again (see the comment at the top of this migration), then migrate again.';
    END IF;
END $$;
