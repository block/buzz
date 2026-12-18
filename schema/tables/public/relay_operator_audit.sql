-- ── Relay operator audit (append-only roster mutation trail) ─────────────────
-- One row per PUT/DELETE /operators/{pubkey} mutation. The roster is the
-- deployment-wide root of trust and its mutations overwrite/remove in place;
-- this append-only trail records who granted, elevated, or revoked whom, and
-- when, so privilege changes are as auditable as the enforcement actions those
-- principals perform. Written only inside the upsert/delete transactions; no
-- UPDATE/DELETE path.

CREATE TABLE relay_operator_audit (
    id            UUID NOT NULL PRIMARY KEY DEFAULT gen_random_uuid(),
    actor_pubkey  BYTEA NOT NULL CHECK (length(actor_pubkey) = 32),
    target_pubkey BYTEA NOT NULL CHECK (length(target_pubkey) = 32),
    op            TEXT NOT NULL CHECK (op IN ('grant', 'revoke')),
    prev_role     TEXT CHECK (prev_role IN ('operator', 'moderator')),
    new_role      TEXT CHECK (new_role IN ('operator', 'moderator')),
    -- created_at is wall-clock occurrence time (clock_timestamp()), informational
    -- only: not monotonic, so it never establishes order.
    created_at    TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    -- Legacy chronology key, and still the read order (ORDER BY seq) while
    -- older relays may write rows without an ordinal. A later change backfills
    -- missing ordinals by per-target seq rank, then drops this column.
    seq           BIGINT GENERATED ALWAYS AS IDENTITY,
    -- Per-target chronology key: one more than the number of audit rows the
    -- target already had, counted under the per-target advisory lock every
    -- roster mutation holds. NULL on rows written before it existed (or by an
    -- older relay), which still count. Not yet a complete order on its own.
    target_ordinal BIGINT
);

CREATE INDEX idx_relay_operator_audit_target
    ON relay_operator_audit (target_pubkey, seq);

-- A writer that skipped the per-target lock fails instead of duplicating an ordinal.
CREATE UNIQUE INDEX idx_relay_operator_audit_target_ordinal
    ON relay_operator_audit (target_pubkey, target_ordinal)
    WHERE target_ordinal IS NOT NULL;
