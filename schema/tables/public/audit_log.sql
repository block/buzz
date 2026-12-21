-- ── Audit log ─────────────────────────────────────────────────────────────────
-- Conformance: "Audit log and observability". Per-community hash chain:
-- uniqueness (community_id, seq) and (community_id, hash). One chain per tenant.
-- (Lane Audit/Dawn builds the chain logic; Lane 0 fixes the scoped schema.)

CREATE TABLE audit_log (
    community_id    UUID NOT NULL,
    seq             BIGINT NOT NULL,
    hash_version    SMALLINT NOT NULL DEFAULT 1 CHECK (hash_version IN (1, 2)),
    hash            BYTEA NOT NULL,
    prev_hash       BYTEA,
    action          VARCHAR(64) NOT NULL,
    actor_pubkey    BYTEA,
    object_id       TEXT,
    detail          JSONB,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (community_id, seq)
);

CREATE UNIQUE INDEX idx_audit_log_hash ON audit_log (community_id, hash);

CREATE INDEX idx_audit_media_actor_hash ON audit_log (actor_pubkey, object_id) WHERE action = 'media_uploaded';

CREATE INDEX idx_audit_media_hash_actor ON audit_log (object_id, actor_pubkey) WHERE action = 'media_uploaded';

CREATE INDEX idx_audit_governance_head ON audit_log (community_id, (detail->>'document'), seq DESC) WHERE action = 'governance_changed';
CREATE INDEX idx_audit_governance_command ON audit_log (community_id, object_id, seq) WHERE action = 'governance_changed';
CREATE INDEX idx_audit_git_landed ON audit_log (community_id, object_id) WHERE action = 'git_landed';

CREATE INDEX idx_audit_git_evidence_head ON audit_log (community_id, ((detail->'evidence')->>'repo'), ((detail->'evidence')->>'head'), seq) WHERE action = 'git_evidence';
CREATE INDEX idx_audit_git_evidence_merge ON audit_log (community_id, ((detail->'evidence')->>'repo'), ((detail->'evidence')->>'merge'), seq) WHERE action = 'git_evidence';
CREATE INDEX idx_audit_git_evidence_event ON audit_log (community_id, object_id) WHERE action = 'git_evidence';
CREATE INDEX idx_audit_git_receipts ON audit_log (community_id, object_id, seq DESC) WHERE action::text IN ('git_landed','git_refused');
