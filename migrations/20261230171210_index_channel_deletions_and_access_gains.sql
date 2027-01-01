-- Artifact sync asks which channels were deleted, or gave readers access, inside
-- a short time window. Without these indexes each read scans every channel. Both
-- are partial: they hold only deleted channels, and channels with a recorded
-- gain ('epoch' means none).
-- Additive: older relays never need them, and the relay reads correctly without
-- them, only slower.
-- Operators who apply migrations out of band on a populated table should
-- prebuild both concurrently:
--   CREATE INDEX CONCURRENTLY idx_channels_deleted
--       ON public.channels (community_id, deleted_at)
--       WHERE deleted_at IS NOT NULL;
--   CREATE INDEX CONCURRENTLY idx_channels_artifact_access_gain
--       ON public.channels (community_id, artifact_access_modified_at)
--       WHERE artifact_access_modified_at > 'epoch';
-- With BUZZ_AUTO_MIGRATE on, this migration builds them inline under the
-- budgets below (docs/database.md Rule 6).
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;
-- The definition check below renders a timestamp, so fix how it prints.
SET LOCAL timezone = 'UTC';
SET LOCAL datestyle = 'ISO, MDY';

-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_deleted') IS NULL THEN
        CREATE INDEX idx_channels_deleted
            ON public.channels (community_id, deleted_at)
            WHERE deleted_at IS NOT NULL;
    END IF;
    IF to_regclass('public.idx_channels_artifact_access_gain') IS NULL THEN
        CREATE INDEX idx_channels_artifact_access_gain
            ON public.channels (community_id, artifact_access_modified_at)
            WHERE artifact_access_modified_at > 'epoch';
    END IF;

    IF (
        SELECT count(*) FROM pg_index i
        WHERE i.indexrelid IN (to_regclass('public.idx_channels_deleted'),
                               to_regclass('public.idx_channels_artifact_access_gain'))
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) IN (
              'CREATE INDEX idx_channels_deleted ON public.channels USING btree (community_id, deleted_at) WHERE (deleted_at IS NOT NULL)',
              'CREATE INDEX idx_channels_artifact_access_gain ON public.channels USING btree (community_id, artifact_access_modified_at) WHERE (artifact_access_modified_at > ''1970-01-01 00:00:00+00''::timestamp with time zone)')
    ) <> 2 THEN
        RAISE EXCEPTION 'Migration 20261230171210 stopped: idx_channels_deleted or idx_channels_artifact_access_gain is invalid or has a different definition; remove it with DROP INDEX CONCURRENTLY, rebuild it with the CREATE INDEX CONCURRENTLY statement in this file, then retry';
    END IF;
END $$;
