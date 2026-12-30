-- ── User mentions activation ─────────────────────────────────────────────────
-- Holds one row once the per-user mentions index has been activated, and is
-- empty before. Every path that queues index items reads it to decide
-- whether to queue, and takes ROW SHARE on the table to do so; activation
-- takes EXCLUSIVE on it, inserts the row and commits, so activation waits for
-- every path that read "not activated" and no index write precedes it. The
-- row is never deleted. Deployment-global: no community_id.

CREATE TABLE user_mentions_activation (
    singleton    BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    activated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
