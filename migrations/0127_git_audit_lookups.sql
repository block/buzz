-- Git evidence lookup, event replay and receipt history. Operators can prebuild each index concurrently.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
DO $$
DECLARE
    mismatch text;
BEGIN
    IF to_regclass('public.idx_audit_git_evidence_head') IS NULL THEN
        CREATE INDEX idx_audit_git_evidence_head ON audit_log (community_id, ((detail->'evidence')->>'repo'), ((detail->'evidence')->>'head'), seq) WHERE action = 'git_evidence';
    END IF;
    IF to_regclass('public.idx_audit_git_evidence_event') IS NULL THEN
        CREATE INDEX idx_audit_git_evidence_event ON audit_log (community_id, object_id) WHERE action = 'git_evidence';
    END IF;
    IF to_regclass('public.idx_audit_git_receipts') IS NULL THEN
        CREATE INDEX idx_audit_git_receipts ON audit_log (community_id, object_id, seq DESC) WHERE action IN ('git_landed','git_refused');
    END IF;
    SELECT expected.name INTO mismatch
    FROM (VALUES
            ('idx_audit_git_evidence_head',
             $definition$CREATE INDEX idx_audit_git_evidence_head ON public.audit_log USING btree (community_id, (((detail -> 'evidence'::text) ->> 'repo'::text)), (((detail -> 'evidence'::text) ->> 'head'::text)), seq) WHERE ((action)::text = 'git_evidence'::text)$definition$),
            ('idx_audit_git_evidence_event',
             $definition$CREATE INDEX idx_audit_git_evidence_event ON public.audit_log USING btree (community_id, object_id) WHERE ((action)::text = 'git_evidence'::text)$definition$),
            ('idx_audit_git_receipts',
             $definition$CREATE INDEX idx_audit_git_receipts ON public.audit_log USING btree (community_id, object_id, seq DESC) WHERE ((action)::text = ANY ((ARRAY['git_landed'::character varying, 'git_refused'::character varying])::text[]))$definition$)
    ) AS expected(name, definition)
    WHERE NOT EXISTS (
        SELECT 1 FROM pg_index i
        WHERE i.indexrelid = to_regclass('public.' || expected.name)
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) = expected.definition
    )
    LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION '% invalid or wrong definition', mismatch;
    END IF;
END $$;
