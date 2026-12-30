-- Additive governance head/replay and Git introducer lookups. Large
-- deployments may prebuild these indexes concurrently before migration;
-- builds here are bounded.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
DO $$
DECLARE
    mismatch text;
BEGIN
    IF to_regclass('public.idx_audit_governance_head') IS NULL THEN
        CREATE INDEX idx_audit_governance_head ON audit_log (community_id, (detail->>'document'), seq DESC) WHERE action = 'governance_changed';
    END IF;
    IF to_regclass('public.idx_audit_governance_command') IS NULL THEN
        CREATE INDEX idx_audit_governance_command ON audit_log (community_id, object_id, seq) WHERE action = 'governance_changed';
    END IF;
    IF to_regclass('public.idx_audit_git_landed') IS NULL THEN
        CREATE INDEX idx_audit_git_landed ON audit_log (community_id, object_id) WHERE action = 'git_landed';
    END IF;
    SELECT expected.name INTO mismatch
    FROM (VALUES
            ('idx_audit_git_landed',
             $definition$CREATE INDEX idx_audit_git_landed ON public.audit_log USING btree (community_id, object_id) WHERE ((action)::text = 'git_landed'::text)$definition$),
            ('idx_audit_governance_command',
             $definition$CREATE INDEX idx_audit_governance_command ON public.audit_log USING btree (community_id, object_id, seq) WHERE ((action)::text = 'governance_changed'::text)$definition$),
            ('idx_audit_governance_head',
             $definition$CREATE INDEX idx_audit_governance_head ON public.audit_log USING btree (community_id, ((detail ->> 'document'::text)), seq DESC) WHERE ((action)::text = 'governance_changed'::text)$definition$)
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
