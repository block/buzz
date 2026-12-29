-- Active non-writer members of each channel, in key order: a capped read of a
-- group's members (push group mentions) stops after the cap without walking
-- past removed members, whose rows stay in channel_members.
-- Operators who apply migrations out of band on a populated table should
-- prebuild this index concurrently:
--   CREATE INDEX CONCURRENTLY idx_channel_members_active
--       ON public.channel_members (community_id, channel_id, pubkey)
--       WHERE removed_at IS NULL AND role <> 'writer';
-- With BUZZ_AUTO_MIGRATE on, this migration builds it inline under the
-- budgets below (docs/database.md Rule 6).
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channel_members_active') IS NULL THEN
        CREATE INDEX idx_channel_members_active
            ON public.channel_members (community_id, channel_id, pubkey)
            WHERE removed_at IS NULL AND role <> 'writer';
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public'
          AND c.relname = 'idx_channel_members_active'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX idx_channel_members_active ON public.channel_members USING btree (community_id, channel_id, pubkey) WHERE ((removed_at IS NULL) AND (role <> ''writer''::member_role))'
    ) THEN
        RAISE EXCEPTION 'Migration 20261218190527 stopped: idx_channel_members_active is invalid or has a different definition; rebuild it with the CREATE INDEX CONCURRENTLY statement in this file';
    END IF;
END $$;
