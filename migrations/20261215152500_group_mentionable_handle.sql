-- Mentionable groups (NOSTR.md, Groups): a group's `handle`, the name people
-- type after `@` to mention it, and whether it is `mentionable`. Owners and
-- admins set both on kind:9007/9002; kind:39000 publishes them. A message
-- names a mentionable group with a `g` tag.
--
-- `mentionable` defaults to false, so every existing group stays as it is.
-- `handle` is lowercase `[a-z0-9-]`, 1-64 characters, and NULL until the
-- group has one: existing groups get one when an owner or admin sets it or
-- turns `mentionable` on. A mentionable group always has a handle.
--
-- Two groups in a community never share a handle; an archived group keeps
-- its handle. The relay stores handles in lowercase, so the index needs no
-- lower(), and reports a refused write as "invalid: a group with handle ...
-- already exists" (`GROUP_HANDLE_INDEX` in crates/buzz-db/src/store/channel.rs).
--
-- Additive and expand-only: the running relay neither reads nor writes these
-- columns. The new columns are all NULL or false, so the partial index starts
-- empty and has nothing to refuse. A deployment that migrates out of band and
-- wants to avoid the inline build may first run, after adding the columns,
--   CREATE UNIQUE INDEX CONCURRENTLY idx_channels_group_handle
--       ON public.channels (community_id, handle)
--       WHERE channel_type = 'group' AND handle IS NOT NULL AND deleted_at IS NULL;
-- and this migration then only verifies it.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
-- pg_get_indexdef qualifies the enum cast below (`public.channel_type`) when
-- `public` is not on the search_path; pin it so the exact compare holds.
SET LOCAL search_path = public, pg_catalog;

ALTER TABLE channels
    ADD COLUMN IF NOT EXISTS mentionable BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS handle VARCHAR(64);

-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_group_handle') IS NULL THEN
        CREATE UNIQUE INDEX idx_channels_group_handle
            ON public.channels (community_id, handle)
            WHERE channel_type = 'group' AND handle IS NOT NULL AND deleted_at IS NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_channels_group_handle'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE UNIQUE INDEX idx_channels_group_handle ON public.channels USING btree (community_id, handle) WHERE ((channel_type = ''group''::channel_type) AND (handle IS NOT NULL) AND (deleted_at IS NULL))'
    ) THEN
        RAISE EXCEPTION 'Migration 20261215152500 stopped: idx_channels_group_handle is invalid or has a different definition. Drop it and build it again, then migrate again.';
    END IF;
END $$;
