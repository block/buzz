-- Which channels a person can read is looked up before most reads. These let
-- that lookup read only indexes: the person's active memberships with the
-- channel and role, then each live channel's type.
-- Additive: relays read correctly without them, only slower. The first one
-- covers what idx_channel_members_pubkey does; a later contract migration drops
-- that one once this has been built everywhere.
-- Operators who apply migrations out of band on populated tables should
-- prebuild both concurrently, then VACUUM both tables, because an index-only
-- scan skips the table only for pages that vacuum has marked all-visible:
--   CREATE INDEX CONCURRENTLY idx_channel_members_pubkey_channel
--       ON public.channel_members (community_id, pubkey, channel_id, role)
--       WHERE removed_at IS NULL;
--   CREATE INDEX CONCURRENTLY idx_channels_live_type
--       ON public.channels (community_id, id, channel_type)
--       WHERE deleted_at IS NULL;
-- With BUZZ_AUTO_MIGRATE on, this migration builds them inline under the
-- budgets below (docs/database.md Rule 6).
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = pg_catalog, public, pg_temp;

-- Check prebuilt indexes before building a missing one, so a bad one is named
-- even while a writer blocks the build. A failed concurrent build must never
-- count as success. An index built below needs no check: it is valid when this
-- transaction commits.
DO $$
DECLARE
    wrong text;
BEGIN
    -- Look up only these two indexes. Rendering every definition in the schema
    -- would wait on a lock held on an unrelated table.
    SELECT string_agg(expected.name, ', ') INTO wrong
    FROM (VALUES
        ('idx_channel_members_pubkey_channel',
         'CREATE INDEX idx_channel_members_pubkey_channel ON public.channel_members USING btree (community_id, pubkey, channel_id, role) WHERE (removed_at IS NULL)'),
        ('idx_channels_live_type',
         'CREATE INDEX idx_channels_live_type ON public.channels USING btree (community_id, id, channel_type) WHERE (deleted_at IS NULL)')
    ) AS expected (name, definition)
    WHERE to_regclass('public.' || expected.name) IS NOT NULL
      AND (pg_get_indexdef(to_regclass('public.' || expected.name)) IS DISTINCT FROM expected.definition
           OR NOT EXISTS (
               SELECT 1 FROM pg_index i
               WHERE i.indexrelid = to_regclass('public.' || expected.name)
                 AND i.indisvalid AND i.indisready AND i.indislive
           ));
    IF wrong IS NOT NULL THEN
        RAISE EXCEPTION 'Migration 20261230173558 stopped: % is invalid or has a different definition; remove it with DROP INDEX CONCURRENTLY, rebuild it with the CREATE INDEX CONCURRENTLY statement in this file, then retry', wrong;
    END IF;

    -- CREATE INDEX IF NOT EXISTS would request a writer-conflicting ShareLock
    -- even for an index that exists, so skip CREATE entirely.
    IF to_regclass('public.idx_channel_members_pubkey_channel') IS NULL THEN
        CREATE INDEX idx_channel_members_pubkey_channel
            ON public.channel_members (community_id, pubkey, channel_id, role)
            WHERE removed_at IS NULL;
    END IF;
    IF to_regclass('public.idx_channels_live_type') IS NULL THEN
        CREATE INDEX idx_channels_live_type
            ON public.channels (community_id, id, channel_type)
            WHERE deleted_at IS NULL;
    END IF;
END $$;
