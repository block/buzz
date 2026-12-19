-- Apply after all operator submitters include the compatibility writer (51a758b5b).
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

DO $$
BEGIN
    IF to_regclass('public.entity_deletion_one_active_user') IS NULL THEN
        CREATE UNIQUE INDEX entity_deletion_one_active_user
            ON entity_deletion_requests (target)
            WHERE entity_type = 'user' AND target NOT LIKE 'read-only:%'
              AND (status IN ('running', 'retry_wait') OR (status = 'approved' AND lease_owner IS NOT NULL));
    END IF;
    IF to_regclass('public.entity_deletion_requests_by_target') IS NULL THEN
        CREATE INDEX entity_deletion_requests_by_target ON entity_deletion_requests (target);
    END IF;
    IF (SELECT count(*) FROM pg_index
        WHERE indexrelid IN (to_regclass('public.entity_deletion_one_active_user'),
                             to_regclass('public.entity_deletion_requests_by_target'))
          AND indisvalid AND indisready AND indislive AND pg_get_indexdef(indexrelid) IN (
            'CREATE UNIQUE INDEX entity_deletion_one_active_user ON public.entity_deletion_requests USING btree (target) WHERE ((entity_type = ''user''::text) AND (target !~~ ''read-only:%''::text) AND ((status = ANY (ARRAY[''running''::text, ''retry_wait''::text])) OR ((status = ''approved''::text) AND (lease_owner IS NOT NULL))))',
            'CREATE INDEX entity_deletion_requests_by_target ON public.entity_deletion_requests USING btree (target)'
        )) <> 2 THEN
        RAISE EXCEPTION 'user deletion request indexes invalid or wrong definition';
    END IF;
END $$;

ALTER TABLE entity_deletion_requests
    DROP CONSTRAINT entity_deletion_requests_entity_type_target_key;
