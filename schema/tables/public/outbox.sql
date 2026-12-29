-- ── Outbox ────────────────────────────────────────────────────────────────────
-- Generic transactional outbox. A writer queues a row in the transaction that
-- makes the change; a worker for the row's `kind` claims it, does the side
-- effect and marks it done, retries it later or fails it. Rows of channel-less
-- work use the all-zero channel id. The application generates `id` (UUIDv7)
-- and every timestamp comes from the database clock.
--
-- A pending row has `next_attempt_at`; a done or failed row has
-- `finished_at` and no `next_attempt_at`. A claim sets `claim_id` and moves
-- `next_attempt_at` to the end of its lease, so a worker that dies leaves the
-- row due again once the lease ends. `dedup_key`, when set, is unique per
-- channel and kind for as long as the row exists. `payload` is the worker's
-- data; a few readers also filter on its fields, always with `kind`: user
-- deletion, and the search `promote` check. Claims and prunes read one
-- (community, channel) scope through `outbox_scope_due`; only the discovery
-- scans and the search `promote` check read across scopes, through
-- `outbox_due` and `outbox_finished`. No triggers, functions or foreign keys.

CREATE TABLE outbox (
    community_id    UUID NOT NULL,
    channel_id      UUID NOT NULL,
    id              UUID NOT NULL,
    kind            TEXT NOT NULL CHECK (length(kind) BETWEEN 1 AND 64),
    dedup_key       TEXT CHECK (length(dedup_key) BETWEEN 1 AND 255),
    payload         JSONB NOT NULL,
    state           TEXT NOT NULL CHECK (state IN ('pending', 'done', 'failed')),
    attempts        INTEGER NOT NULL CHECK (attempts >= 0),
    max_attempts    INTEGER NOT NULL CHECK (max_attempts >= 1),
    next_attempt_at TIMESTAMPTZ,
    claim_id        UUID,
    expires_at      TIMESTAMPTZ,
    last_error      TEXT CHECK (length(last_error) <= 1024),
    created_at      TIMESTAMPTZ NOT NULL,
    finished_at     TIMESTAMPTZ,
    PRIMARY KEY (community_id, channel_id, id),
    UNIQUE (community_id, channel_id, kind, dedup_key)
);
CREATE INDEX outbox_due ON outbox (kind, next_attempt_at);
CREATE INDEX outbox_scope_due ON outbox (community_id, channel_id, kind, next_attempt_at);
CREATE INDEX outbox_finished ON outbox (kind, finished_at);
