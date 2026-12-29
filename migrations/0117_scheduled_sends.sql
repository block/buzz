-- NIP-SL scheduled sends table.
-- Additive: the currently deployed relay ignores this table (and skips
-- unlisted community_id tables during deletion); Send Later flags default off
-- until PR #10161 and this release are deployed fleet-wide.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- One row per schedule address. Every writer goes through community
-- admission, and every state change is a conditional update of one row.
-- Per-author writes serialize on a transaction advisory lock for pending quota
-- and ended-instruction retention. A process that takes up a due schedule holds
-- it until `claimed_until`, and the others leave it alone until then.
-- Under NIP-FI, `issuer`, `iat_secs`/`iat_nanos`, and `admitted_at_secs`/
-- `admitted_at_nanos` record the admitting assertion and its storage-clock
-- admission instant so scheduled-send acceptance, background disconnect
-- sweeps, and release-time enforcement can match against `nip_fi_disconnects`
-- without coupling `POST /api/nip-fi/disconnect` to tenant tables.
CREATE TABLE scheduled_sends (
    community_id UUID NOT NULL,
    author BYTEA NOT NULL CHECK (length(author) = 32),
    schedule_id TEXT NOT NULL CHECK (octet_length(schedule_id) = 32),
    generation BIGINT NOT NULL CHECK (generation > 0),
    state TEXT NOT NULL CHECK (state IN ('pending', 'sent', 'failed', 'missed', 'cancelled', 'author_cancelled')),
    reason TEXT,
    not_before BIGINT NOT NULL,
    claimed_until BIGINT,
    instruction_id BYTEA NOT NULL CHECK (length(instruction_id) = 32),
    instruction_created_at BIGINT NOT NULL,
    instruction_stored BOOLEAN NOT NULL,
    channel_id UUID,
    issuer TEXT,
    iat_secs BIGINT,
    iat_nanos INTEGER CHECK (iat_nanos IS NULL OR (iat_nanos >= 0 AND iat_nanos < 1000000000)),
    admitted_at_secs BIGINT,
    admitted_at_nanos INTEGER CHECK (admitted_at_nanos IS NULL OR (admitted_at_nanos >= 0 AND admitted_at_nanos < 1000000000)),
    owner BYTEA CHECK (owner IS NULL OR length(owner) = 32),
    owner_provenance TEXT NOT NULL DEFAULT 'none' CHECK (owner_provenance IN ('none', 'nip_fi', 'nip_oa')),
    ended_at BIGINT,
    status_id BYTEA CHECK (status_id IS NULL OR length(status_id) = 32),
    status_created_at BIGINT,
    PRIMARY KEY (community_id, author, schedule_id),
    -- Written with IS NULL: pgschema drops a table CHECK that contains IS NOT NULL.
    CONSTRAINT scheduled_sends_pending_not_ended CHECK ((state = 'pending') = (ended_at IS NULL)),
    CONSTRAINT scheduled_sends_issuer_has_iat CHECK ((issuer IS NULL) = (iat_secs IS NULL)),
    CONSTRAINT scheduled_sends_iat_complete CHECK ((iat_secs IS NULL) = (iat_nanos IS NULL)),
    CONSTRAINT scheduled_sends_issuer_has_admitted CHECK ((issuer IS NULL) = (admitted_at_secs IS NULL)),
    CONSTRAINT scheduled_sends_admitted_complete CHECK ((admitted_at_secs IS NULL) = (admitted_at_nanos IS NULL)),
    CONSTRAINT scheduled_sends_owner_provenance_complete CHECK (NOT (owner_provenance <> 'none' AND owner IS NULL) AND NOT (owner_provenance = 'nip_fi' AND issuer IS NULL))
);
CREATE INDEX idx_scheduled_sends_pending_due
    ON scheduled_sends (not_before, community_id, author, schedule_id) WHERE state = 'pending';
CREATE INDEX idx_scheduled_sends_awaiting_status
    ON scheduled_sends (not_before) WHERE state = 'cancelled' AND status_id IS NULL;
CREATE INDEX idx_scheduled_sends_author_pending
    ON scheduled_sends (community_id, author) WHERE state = 'pending';
CREATE INDEX idx_scheduled_sends_author_ended_text
    ON scheduled_sends (community_id, author, ended_at DESC, schedule_id) WHERE instruction_stored AND state <> 'pending';
CREATE INDEX idx_scheduled_sends_expire_text
    ON scheduled_sends (ended_at, community_id) WHERE instruction_stored AND state IN ('failed', 'missed');
CREATE INDEX idx_scheduled_sends_community_expire_text
    ON scheduled_sends (community_id, ended_at) WHERE instruction_stored AND state IN ('failed', 'missed');
CREATE INDEX idx_scheduled_sends_expire_status
    ON scheduled_sends (ended_at, community_id) WHERE ended_at IS NOT NULL AND NOT (state = 'cancelled' AND status_id IS NULL);
CREATE INDEX idx_scheduled_sends_community_expire_status
    ON scheduled_sends (community_id, ended_at) WHERE ended_at IS NOT NULL AND NOT (state = 'cancelled' AND status_id IS NULL);
CREATE INDEX idx_scheduled_sends_channel
    ON scheduled_sends (community_id, channel_id) WHERE state = 'pending';
CREATE INDEX idx_scheduled_sends_owner
    ON scheduled_sends (community_id, owner) WHERE state = 'pending' AND owner IS NOT NULL;
CREATE INDEX idx_scheduled_sends_issuer_author
    ON scheduled_sends (issuer, author) WHERE state = 'pending' AND issuer IS NOT NULL;
CREATE INDEX idx_scheduled_sends_issuer_owner
    ON scheduled_sends (issuer, owner) WHERE state = 'pending' AND issuer IS NOT NULL AND owner IS NOT NULL;

-- Deferred-action (NIP-SL) indexes on the shared NIP-FI disconnect store.
CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_mode_issuer_retained
    ON nip_fi_disconnects (mode, issuer, retain_until_secs)
    WHERE NOT is_active;
CREATE INDEX IF NOT EXISTS idx_nip_fi_disconnects_sweep_recorded
    ON nip_fi_disconnects (mode, recorded_at_secs, recorded_at_nanos, id);
