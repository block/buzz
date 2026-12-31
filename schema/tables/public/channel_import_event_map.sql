-- Unused: imports find earlier messages by their `buzz:import-id` tag. A later
-- release drops this table (docs/database.md, "Retiring a tenant-owned table").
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
