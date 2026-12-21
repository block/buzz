-- Effective default channels per community: the open, unarchived stream
-- channels with `auto_join` set and `admin_adds` off. On a community that
-- does not require relay membership, every human AUTH lists the ones the
-- person has never joined (`list_never_joined_auto_join_channels` in
-- crates/buzz-db/src/store/channel.rs), and `list_auto_join_channels` reads
-- the same set. Without this index those reads walk every open channel in the
-- community to find the few that are flagged. The partial index holds only
-- flagged rows, so it stays tiny and each read becomes one index probe.
-- Additive and expand-only: the running relay ignores it or uses it.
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
--   CREATE INDEX CONCURRENTLY idx_channels_auto_join ON public.channels (community_id)
--       WHERE auto_join AND NOT admin_adds AND channel_type = 'stream'
--         AND visibility = 'open' AND archived_at IS NULL AND deleted_at IS NULL;
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
-- pg_get_indexdef qualifies the enum casts below (`public.channel_type`) when
-- `public` is not on the search_path; pin it so the exact compare holds.
SET LOCAL search_path = public, pg_catalog;
-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_auto_join') IS NULL THEN
        CREATE INDEX idx_channels_auto_join
            ON public.channels (community_id)
            WHERE auto_join AND NOT admin_adds AND channel_type = 'stream'
              AND visibility = 'open' AND archived_at IS NULL AND deleted_at IS NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_channels_auto_join'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX idx_channels_auto_join ON public.channels USING btree (community_id) WHERE (auto_join AND (NOT admin_adds) AND (channel_type = ''stream''::channel_type) AND (visibility = ''open''::channel_visibility) AND (archived_at IS NULL) AND (deleted_at IS NULL))'
    ) THEN
        RAISE EXCEPTION 'Migration 20261209192103 stopped: idx_channels_auto_join is invalid or has a different definition. Drop it, build it again (see the comment at the top of this migration), then migrate again.';
    END IF;
END $$;
