-- Source-message to Nostr event-ID mapping for cross-batch thread resolution and
-- idempotent retries within an import session.
CREATE TABLE channel_import_event_map (
    community_id UUID NOT NULL,
    channel_id UUID NOT NULL,
    job_id UUID NOT NULL,
    source_message_id TEXT NOT NULL CHECK (length(source_message_id) BETWEEN 1 AND 256),
    event_id BYTEA CHECK (length(event_id) = 32),
    event_created_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, channel_id, job_id, source_message_id),
    CONSTRAINT chk_channel_import_event_map_event_pair
        CHECK ((event_id IS NULL) = (event_created_at IS NULL))
);

CREATE INDEX idx_channel_import_event_map_source
    ON channel_import_event_map (community_id, channel_id, source_message_id);
