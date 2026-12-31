-- Git check results bound to a merge are found by the merge they publish. Operators can prebuild the index concurrently.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';
DO $$
BEGIN
    IF to_regclass('public.idx_audit_git_evidence_merge') IS NULL THEN
        CREATE INDEX idx_audit_git_evidence_merge ON audit_log (community_id, ((detail->'evidence')->>'repo'), ((detail->'evidence')->>'merge'), seq) WHERE action = 'git_evidence';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        WHERE i.indexrelid = to_regclass('public.idx_audit_git_evidence_merge')
          AND i.indisvalid AND i.indisready AND i.indislive
          AND pg_get_indexdef(i.indexrelid) = $definition$CREATE INDEX idx_audit_git_evidence_merge ON public.audit_log USING btree (community_id, (((detail -> 'evidence'::text) ->> 'repo'::text)), (((detail -> 'evidence'::text) ->> 'merge'::text)), seq) WHERE ((action)::text = 'git_evidence'::text)$definition$
    ) THEN
        RAISE EXCEPTION 'idx_audit_git_evidence_merge invalid or wrong definition';
    END IF;
END $$;
