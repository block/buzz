-- Durable jobs after best-effort post-commit enqueue. Updated application
-- writers may drop push work on overload/failure/shutdown; messages remain
-- authoritative. Legacy writers may still enqueue in their event transaction.
-- Processing is idempotent through the outbox endpoint/event unique key.
CREATE TABLE push_match_queue (
    community_id UUID NOT NULL,
    event_id BYTEA NOT NULL CHECK (length(event_id) = 32),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','matching')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_until TIMESTAMPTZ,
    claim_id UUID,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    ordinary_done BOOLEAN,
    PRIMARY KEY (community_id, event_id)
);
CREATE INDEX push_match_queue_due
    ON push_match_queue (next_attempt_at, created_at) WHERE state = 'pending';
CREATE INDEX push_match_queue_recovery
    ON push_match_queue (lease_until) WHERE state = 'matching';
-- Due order per matcher stage: both claims filter on
-- COALESCE(ordinary_done, false) = <stage> and order by (next_attempt_at,
-- created_at) (MATCH_CANDIDATE_SQL and MATCH_CLAIM_SQL in
-- crates/buzz-db/src/store/push.rs). The two indexes above serve relays that
-- predate the split and are dropped by a later contract migration.
CREATE INDEX push_match_queue_due_stage
    ON push_match_queue (COALESCE(ordinary_done, false), next_attempt_at, created_at);
