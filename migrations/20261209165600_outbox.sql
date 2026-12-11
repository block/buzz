-- The generic transactional outbox; see schema/tables/public/outbox.sql.
-- Its writers use community admission (docs/database.md). A new, empty table.
SET LOCAL lock_timeout = '5s';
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
