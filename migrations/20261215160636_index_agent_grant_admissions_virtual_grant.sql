-- Active virtual-grant maintenance index on `agent_grant_admissions`.
-- Operators who apply migrations out of band on a populated table should
-- prebuild this index concurrently after 20261215160634_nip_fi_virtual_allowlist.sql:
--   CREATE INDEX CONCURRENTLY idx_agent_grant_admissions_active_virtual_grant
--       ON public.agent_grant_admissions (community_id, event_id)
--       WHERE NOT disabled AND virtual_grant_generation IS NOT NULL;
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
    IF to_regclass('public.idx_agent_grant_admissions_active_virtual_grant') IS NULL THEN
        CREATE INDEX idx_agent_grant_admissions_active_virtual_grant
            ON public.agent_grant_admissions (community_id, event_id)
            WHERE NOT disabled AND virtual_grant_generation IS NOT NULL;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public'
          AND c.relname = 'idx_agent_grant_admissions_active_virtual_grant'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX idx_agent_grant_admissions_active_virtual_grant ON public.agent_grant_admissions USING btree (community_id, event_id) WHERE ((NOT disabled) AND (virtual_grant_generation IS NOT NULL))'
    ) THEN
        RAISE EXCEPTION 'Migration 20261215160636 stopped: idx_agent_grant_admissions_active_virtual_grant is invalid or has a different definition; see docs/nip-fi-virtual-issuer-deployment.md';
    END IF;
END $$;
