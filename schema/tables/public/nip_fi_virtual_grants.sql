CREATE TABLE nip_fi_virtual_grants (
    community_id UUID NOT NULL,
    pubkey BYTEA NOT NULL CHECK (length(pubkey) = 32),
    -- NULL while the operator switch is off, preserving the community's list.
    generation BIGINT CHECK (generation > 0),
    PRIMARY KEY (community_id, pubkey)
);
