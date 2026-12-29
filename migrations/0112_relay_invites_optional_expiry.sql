SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- A NULL expires_at is an invite that never expires. Readers tolerate NULL
-- since the previous release; deploy it everywhere before this migration.
ALTER TABLE relay_invites ALTER COLUMN expires_at DROP NOT NULL;

-- Retention reaps revoked invites too, including ones that never expire.
-- A deployment too large for these budgets prebuilds it concurrently.
DO $$
BEGIN
    IF to_regclass('public.relay_invites_revoked_at_idx') IS NULL THEN
        CREATE INDEX relay_invites_revoked_at_idx ON relay_invites (revoked_at)
            WHERE revoked_at IS NOT NULL;
    END IF;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public'
          AND c.relname = 'relay_invites_revoked_at_idx'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX relay_invites_revoked_at_idx ON public.relay_invites USING btree (revoked_at) WHERE (revoked_at IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'relay_invites_revoked_at_idx invalid or wrong definition; see docs/thread-window-deployment.md';
    END IF;
END $$;
