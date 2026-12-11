-- Expand only: old relays ignore the new projection and lookup index.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE nip_fi_directory_heads (
    community_id UUID NOT NULL,
    pubkey TEXT NOT NULL,
    issuer TEXT NOT NULL,
    issued_at NUMERIC(30, 0) NOT NULL,
    admitted_at TIMESTAMPTZ NOT NULL,
    revoked_through_admission NUMERIC(30, 0),
    event JSONB,
    seeded BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (community_id, pubkey)
);

DO $$
BEGIN
    IF to_regclass('public.idx_nip_fi_profile_heads_username') IS NULL THEN
        CREATE INDEX idx_nip_fi_profile_heads_username ON public.nip_fi_profile_heads (
            community_id, issuer,
            (jsonb_path_query_first(event, 'strict $.tags[*] ? (@[0] == "username")[1]', '{}', true) #>> '{}'),
            issued_at DESC, pubkey
        );
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_index i
        WHERE i.indexrelid = to_regclass('public.idx_nip_fi_profile_heads_username')
          AND i.indrelid = 'public.nip_fi_profile_heads'::regclass
          AND i.indisvalid AND i.indisready AND i.indislive
          AND NOT i.indisunique AND i.indpred IS NULL
          AND pg_get_indexdef(i.indexrelid) = 'CREATE INDEX idx_nip_fi_profile_heads_username ON public.nip_fi_profile_heads USING btree (community_id, issuer, ((jsonb_path_query_first(event, ''strict $."tags"[*]?(@[0] == "username")[1]''::jsonpath, ''{}''::jsonb, true) #>> ''{}''::text[])), issued_at DESC, pubkey)'
    ) THEN
        RAISE EXCEPTION 'idx_nip_fi_profile_heads_username is invalid or has a different definition';
    END IF;
END $$;
