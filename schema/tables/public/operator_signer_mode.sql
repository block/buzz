-- Dual-control signer mode; no row means 1 signer.
CREATE TABLE operator_signer_mode (
    singleton BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    signers SMALLINT NOT NULL CHECK (signers IN (1, 2)),
    command_id UUID NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
