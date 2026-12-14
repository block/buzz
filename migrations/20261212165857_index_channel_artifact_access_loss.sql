SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

-- Index only channels with a recorded loss. Operators who apply schema out of
-- band can build this index concurrently after adding the columns.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_artifact_access_loss') IS NULL THEN
        CREATE INDEX idx_channels_artifact_access_loss ON public.channels
            (community_id, GREATEST(artifact_listed_access_lost_at, artifact_open_access_lost_at, artifact_member_access_lost_at))
            WHERE GREATEST(artifact_listed_access_lost_at, artifact_open_access_lost_at, artifact_member_access_lost_at) IS NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index
        WHERE indexrelid = to_regclass('public.idx_channels_artifact_access_loss')
          AND indisvalid AND indisready AND indislive
          AND pg_get_indexdef(indexrelid) =
              'CREATE INDEX idx_channels_artifact_access_loss ON public.channels USING btree (community_id, GREATEST(artifact_listed_access_lost_at, artifact_open_access_lost_at, artifact_member_access_lost_at)) WHERE (GREATEST(artifact_listed_access_lost_at, artifact_open_access_lost_at, artifact_member_access_lost_at) IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'idx_channels_artifact_access_loss is invalid or has a different definition';
    END IF;
END $$;

