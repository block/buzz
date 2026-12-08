-- A revoke's replay lookup runs under the authority fences, so it must not
-- scan git_grants. Also makes one revoke event revoke at most one grant.
-- Large deployments may prebuild this index concurrently before migration;
-- the build here is bounded.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
DO $$
BEGIN
    IF to_regclass('public.idx_git_grants_revoke_event') IS NULL THEN
        CREATE UNIQUE INDEX idx_git_grants_revoke_event ON git_grants (community_id, revoke_event_id) WHERE revoke_event_id IS NOT NULL;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        WHERE i.indexrelid = 'public.idx_git_grants_revoke_event'::regclass
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE UNIQUE INDEX idx_git_grants_revoke_event ON public.git_grants USING btree (community_id, revoke_event_id) WHERE (revoke_event_id IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'idx_git_grants_revoke_event invalid or wrong definition';
    END IF;
END $$;
