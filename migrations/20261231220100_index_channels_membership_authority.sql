-- The channels that name a membership authority (NIP-MA), by community and
-- authority. A reader of a channel's kind:39000 looks these up on every such
-- read to find the channels it may read without being a member
-- (`Db::group_metadata_channels` in
-- crates/buzz-db/src/store/authority_metadata.rs). A later change in the same
-- stack adds the same lookup for kind:39002 (`Db::member_list_grants` in
-- crates/buzz-db/src/store/membership_authority.rs). Without this index those
-- reads walk every channel of the community to find the few that have an
-- authority. The partial index holds only those rows, so it stays tiny.
-- Additive and expand-only: the running relay ignores it.
--
-- Rollout: build the index concurrently before this migration, which then
-- only verifies it. Every deployment that applies migrations out of band does
-- this on the primary:
--   1. Apply and commit 20261231220000_channel_membership_authority.sql. It
--      adds the column the index is on, so the build fails without it.
--   2. Run the CREATE INDEX CONCURRENTLY below. It does not block writes.
--   3. Check that the index is valid (pg_index.indisvalid). If the build
--      failed, DROP INDEX CONCURRENTLY it and run step 2 again.
--   4. Apply this migration.
-- With BUZZ_AUTO_MIGRATE on, nothing is prebuilt, so this migration builds
-- the index inline under the budgets below (docs/database.md Rule 6).
-- CONCURRENTLY cannot run here: sqlx runs each migration in a transaction.
--   CREATE INDEX CONCURRENTLY idx_channels_membership_authority
--       ON public.channels (community_id, membership_authority)
--       WHERE membership_authority IS NOT NULL AND deleted_at IS NULL;
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
SET LOCAL search_path = public, pg_catalog;

-- IF NOT EXISTS still requests a writer-conflicting ShareLock before checking
-- whether the index exists. Bypass CREATE entirely for a prebuilt index, then
-- validate it below; a failed concurrent build must never count as success.
DO $$
BEGIN
    IF to_regclass('public.idx_channels_membership_authority') IS NULL THEN
        CREATE INDEX idx_channels_membership_authority
            ON public.channels (community_id, membership_authority)
            WHERE membership_authority IS NOT NULL AND deleted_at IS NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'idx_channels_membership_authority'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX idx_channels_membership_authority ON public.channels USING btree (community_id, membership_authority) WHERE ((membership_authority IS NOT NULL) AND (deleted_at IS NULL))'
    ) THEN
        RAISE EXCEPTION 'Migration 20261231220100 stopped: idx_channels_membership_authority is invalid or has a different definition. Drop it, build it again (see the comment at the top of this migration), then migrate again.';
    END IF;
END $$;
