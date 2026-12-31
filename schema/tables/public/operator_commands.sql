-- Operator command proposals, approvals and executed receipts (dual control).
-- `effects_pending`: the effect after commit an executed command still owes.
CREATE TABLE operator_commands (
    id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 64),
    intent JSONB NOT NULL,
    target_community UUID,
    proposed_by BYTEA NOT NULL CHECK (length(proposed_by) = 32),
    proposed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    approved_by BYTEA CHECK (length(approved_by) = 32),
    approved_at TIMESTAMPTZ,
    cancelled_by BYTEA CHECK (length(cancelled_by) = 32),
    cancelled_at TIMESTAMPTZ,
    executed_at TIMESTAMPTZ,
    receipt JSONB,
    effects_pending JSONB,
    CONSTRAINT operator_commands_approval_shape CHECK (
        (approved_by IS NULL) = (approved_at IS NULL)
        AND (approved_by IS NULL OR approved_by <> proposed_by)
    ),
    -- A purge cancels a pending command with no canceller (cancelled_by NULL),
    -- which only a redacted intent may carry.
    CONSTRAINT operator_commands_cancel_shape CHECK (
        (cancelled_by IS NULL OR NOT (cancelled_at IS NULL))
        AND (NOT (cancelled_by IS NULL) OR cancelled_at IS NULL
            OR intent = '{"redacted": true}'::jsonb)
    ),
    -- No `IS NOT NULL` under an OR: pgschema drops such a CHECK from the
    -- desired state.
    CONSTRAINT operator_commands_outcome_shape CHECK (
        (executed_at IS NULL) = (receipt IS NULL)
        AND (executed_at IS NULL OR cancelled_at IS NULL)
        AND (effects_pending IS NULL OR NOT (executed_at IS NULL))
    )
);

CREATE INDEX operator_commands_pending
    ON operator_commands (proposed_at)
    WHERE executed_at IS NULL AND cancelled_at IS NULL;
