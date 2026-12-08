-- Target individual search index generations from search_outbox rows so the
-- indexer can fan out live (NULL) rows to every writable generation and narrow
-- or park rows per generation; see schema/tables/public/search_outbox.sql.
-- The partial index on non-NULL generations supports blue/green promote guards
-- (checking whether any outbox rows remain tagged for the building generation)
-- and retired-generation cleanup.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE search_outbox
    ADD COLUMN IF NOT EXISTS generation BIGINT;

DO $$
BEGIN
    IF to_regclass('public.search_outbox_generation') IS NULL THEN
        CREATE INDEX search_outbox_generation
            ON public.search_outbox (generation)
            WHERE generation IS NOT NULL;
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'search_outbox_generation'
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) =
              'CREATE INDEX search_outbox_generation ON public.search_outbox USING btree (generation) WHERE (generation IS NOT NULL)'
    ) THEN
        RAISE EXCEPTION 'search_outbox_generation invalid or wrong definition';
    END IF;
END $$;
