-- Contract: two groups in a community never share a name, ignoring case. A
-- group counts until it is deleted; an archived one still holds its name.
-- This is its own index, so a group may share a stream's name: widening
-- idx_channels_listed_name (0083) would drop an index the deployed relay
-- maps errors by, and dropping one is contract-only (docs/database.md
-- Rule 5). The relay reports a refused write as "invalid: a group named ...
-- already exists" (`GROUP_NAME_INDEX` in crates/buzz-db/src/store/channel.rs).
--
-- Additive, and separate from 0121: a new enum value cannot be used in the
-- transaction that adds it. No group exists before this release, so the
-- index has no duplicates to refuse. The migration builds it itself under
-- the lock and statement budgets below, as 0049 does (docs/database.md
-- Rule 6); a deployment too large for them migrates out of band and builds
-- the index concurrently first, and the migration then only verifies it.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
-- pg_get_indexdef qualifies the enum cast below (`public.channel_type`) when
-- `public` is not on the search_path; pin it so the exact compare holds.
SET LOCAL search_path = public, pg_catalog;
-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_group_name') IS NULL THEN
        CREATE UNIQUE INDEX idx_channels_group_name
            ON public.channels (community_id, lower(name))
            WHERE channel_type = 'group' AND deleted_at IS NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_channels_group_name'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE UNIQUE INDEX idx_channels_group_name ON public.channels USING btree (community_id, lower((name)::text)) WHERE ((channel_type = ''group''::channel_type) AND (deleted_at IS NULL))'
    ) THEN
        RAISE EXCEPTION 'Migration 0122 stopped: idx_channels_group_name is invalid or has a different definition. Drop it and build it again, then migrate again.';
    END IF;
END $$;
