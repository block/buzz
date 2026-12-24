-- Optional dual control for operator actions. An operator command records one
-- proposed operator action and, once its quorum signs, its executed receipt.
-- The signer mode says how many distinct operators an `Operators` action
-- needs (absent row: 1). Service operators are machine identities allowed the
-- single-operator actions plus expected-owner transfer. All three tables are
-- deployment-wide; `target_community` is provenance only.
--
-- `effects_pending` holds the effect after commit an executed command still
-- owes (cache invalidation, a members-only sweep, discovery publication),
-- written with the receipt and cleared once the effect completes; a replay
-- runs only what is still outstanding.
--
-- operator_commands is provenance-only: community deletion severs
-- `target_community` and redacts `intent` and `receipt` to
-- `{"redacted":true}`, keeping id, kind, signers and timestamps as the
-- deployment's approval audit.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE IF NOT EXISTS operator_commands (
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

CREATE INDEX IF NOT EXISTS operator_commands_pending
    ON operator_commands (proposed_at)
    WHERE executed_at IS NULL AND cancelled_at IS NULL;

CREATE TABLE IF NOT EXISTS operator_signer_mode (
    singleton BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    signers SMALLINT NOT NULL CHECK (signers IN (1, 2)),
    command_id UUID NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS service_operators (
    pubkey BYTEA PRIMARY KEY CHECK (length(pubkey) = 32),
    command_id UUID NOT NULL,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE community_deletion_approvals ADD COLUMN IF NOT EXISTS command_id UUID;
ALTER TABLE entity_deletion_approvals ADD COLUMN IF NOT EXISTS command_id UUID;

INSERT INTO _operator_global_tables (table_name, reason) VALUES
    ('operator_commands', 'deployment-wide operator command proposals, approvals and receipts'),
    ('operator_signer_mode', 'deployment-wide dual-control signer mode'),
    ('service_operators', 'deployment-wide service operator identities')
ON CONFLICT DO NOTHING;
