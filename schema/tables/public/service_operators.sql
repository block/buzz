-- Service operator identities (single-operator actions plus expected-owner transfer).
CREATE TABLE service_operators (
    pubkey BYTEA PRIMARY KEY CHECK (length(pubkey) = 32),
    command_id UUID NOT NULL,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
