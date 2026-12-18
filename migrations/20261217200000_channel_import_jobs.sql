SET LOCAL lock_timeout = '5s';

-- Opt-in per-channel historical import jobs backed by pre-staged object-storage exports.
CREATE TABLE channel_import_jobs (
    community_id UUID NOT NULL,
    id UUID NOT NULL,
    source_type TEXT NOT NULL CHECK (source_type IN ('slack')),
    source_channel_id TEXT NOT NULL CHECK (length(source_channel_id) BETWEEN 1 AND 128),
    source_channel_name TEXT NOT NULL CHECK (length(source_channel_name) BETWEEN 1 AND 256),
    target_mode TEXT NOT NULL CHECK (target_mode IN ('existing', 'new')),
    target_channel_id UUID,
    target_channel_name TEXT NOT NULL CHECK (length(target_channel_name) BETWEEN 1 AND 256),
    cutoff_before_ts BIGINT,
    requester_pubkey BYTEA NOT NULL CHECK (length(requester_pubkey) = 32),
    status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'completed', 'failed')),
    lease_token UUID,
    lease_expires_at TIMESTAMPTZ,
    attribution_map JSONB,
    nip_fi_issuer TEXT,
    nip_fi_owner BYTEA CHECK (nip_fi_owner IS NULL OR length(nip_fi_owner) = 32),
    nip_fi_iat_secs BIGINT,
    nip_fi_iat_nanos INTEGER,
    nip_fi_admitted_at_secs BIGINT,
    nip_fi_admitted_at_nanos INTEGER,
    warm_until TIMESTAMPTZ,
    writer_pinned_until TIMESTAMPTZ,
    total_messages INTEGER NOT NULL DEFAULT 0 CHECK (total_messages >= 0),
    imported_messages INTEGER NOT NULL DEFAULT 0 CHECK (imported_messages >= 0),
    imported_threads INTEGER NOT NULL DEFAULT 0 CHECK (imported_threads >= 0),
    error_message TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    started_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, id)
);

CREATE UNIQUE INDEX idx_channel_import_jobs_active_source
    ON channel_import_jobs (community_id, source_type, source_channel_id)
    WHERE status IN ('queued', 'running', 'completed');

CREATE INDEX idx_channel_import_jobs_queued
    ON channel_import_jobs (created_at ASC, id ASC)
    WHERE status = 'queued';

CREATE INDEX idx_channel_import_jobs_running_lease
    ON channel_import_jobs (lease_expires_at)
    WHERE status = 'running';

CREATE INDEX idx_channel_import_jobs_writer_pin
    ON channel_import_jobs (community_id, target_channel_id)
    WHERE status = 'running' OR writer_pinned_until IS NOT NULL;
