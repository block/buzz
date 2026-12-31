SET LOCAL lock_timeout = '5s';

-- Opt-in per-channel historical import sessions for bounded, resumable bulk ingestion.
-- Keyed by (community_id, channel_id, id) so all session queries stay channel-scoped.
CREATE TABLE channel_import_jobs (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    id UUID NOT NULL,
    source_namespace TEXT NOT NULL CHECK (length(source_namespace) BETWEEN 1 AND 128),
    source_channel_id TEXT NOT NULL CHECK (length(source_channel_id) BETWEEN 1 AND 128),
    source_channel_name TEXT NOT NULL CHECK (length(source_channel_name) BETWEEN 1 AND 256),
    requester_pubkey BYTEA NOT NULL CHECK (length(requester_pubkey) = 32),
    require_private_target BOOLEAN NOT NULL DEFAULT false,
    status TEXT NOT NULL DEFAULT 'warming_up'
        CHECK (status IN ('warming_up', 'active', 'completed', 'aborted')),
    session_expires_at TIMESTAMPTZ,
    warm_until TIMESTAMPTZ NOT NULL,
    writer_pinned_until TIMESTAMPTZ,
    last_batch_seq BIGINT NOT NULL DEFAULT 0 CHECK (last_batch_seq >= 0),
    last_batch_digest BYTEA CHECK (last_batch_digest IS NULL OR length(last_batch_digest) = 32),
    total_messages INTEGER NOT NULL DEFAULT 0 CHECK (total_messages >= 0),
    imported_messages INTEGER NOT NULL DEFAULT 0 CHECK (imported_messages >= 0),
    imported_threads INTEGER NOT NULL DEFAULT 0 CHECK (imported_threads >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    completed_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, channel_id, id)
);

CREATE UNIQUE INDEX idx_channel_import_jobs_active_channel
    ON channel_import_jobs (community_id, channel_id)
    WHERE status IN ('warming_up', 'active');

CREATE INDEX idx_channel_import_jobs_writer_pin
    ON channel_import_jobs (writer_pinned_until, community_id, channel_id)
    WHERE writer_pinned_until IS NOT NULL;

CREATE INDEX idx_channel_import_jobs_private_target
    ON channel_import_jobs (community_id, channel_id)
    WHERE require_private_target;

-- Source-message to Nostr event-ID mapping for cross-batch thread resolution and
-- idempotent retries within an import session.
CREATE TABLE channel_import_event_map (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    job_id UUID NOT NULL,
    source_message_id TEXT NOT NULL CHECK (length(source_message_id) BETWEEN 1 AND 256),
    event_id BYTEA NOT NULL CHECK (length(event_id) = 32),
    event_created_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (community_id, channel_id, job_id, source_message_id)
);

CREATE INDEX idx_channel_import_event_map_source
    ON channel_import_event_map (community_id, channel_id, source_message_id);
