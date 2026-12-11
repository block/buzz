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
