-- The artifact-sync recovery marker moves onto the channel. A channel
-- writer that changes a channel's access policy (visibility, TTL, unlisted)
-- or deletes it stamps `channels.artifact_policy_modified_at` in the same
-- statement, so the write touches one channel and no longer locks the
-- community row. `artifact_sync_boundary` reads the newest of that column
-- over the community's channels and `communities.artifact_policy_modified_at`,
-- which older relays still write during a rolling deploy.
--
-- Additive and expand-only: a nullable column with no default (metadata
-- only), and a partial index that holds only channels whose policy changed.
-- The running relay ignores both. The `communities` column stays until a
-- later contract release.
--
-- Rollout: build the index concurrently first, then apply this migration,
-- which only verifies it. Every deployment that applies migrations out of
-- band does this on the primary:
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

ALTER TABLE channels ADD COLUMN IF NOT EXISTS artifact_policy_modified_at TIMESTAMPTZ;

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
        RAISE EXCEPTION 'Migration 20261210220015 stopped: idx_channels_artifact_policy is invalid or has a different definition. Drop it, build it again (see the comment at the top of this migration), then migrate again.';
    END IF;
END $$;
