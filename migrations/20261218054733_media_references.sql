SET LOCAL lock_timeout = '5s';

SET LOCAL statement_timeout = '30s';

CREATE TABLE IF NOT EXISTS media_references (
    community_id UUID NOT NULL,
    sha256 TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    url_base TEXT NOT NULL CHECK (length(url_base) <= 255),
    event_created_at TIMESTAMPTZ NOT NULL,
    event_id BYTEA NOT NULL CHECK (octet_length(event_id) = 32),
    source_mask SMALLINT NOT NULL CHECK (source_mask IN (1, 2, 3)),
    PRIMARY KEY (community_id, sha256, url_base, event_created_at, event_id)
);

CREATE INDEX IF NOT EXISTS idx_media_references_link_preview
    ON media_references (community_id, sha256, url_base, event_created_at, event_id)
    WHERE (source_mask & 2) <> 0;

CREATE INDEX IF NOT EXISTS idx_media_references_event
    ON media_references (community_id, event_created_at, event_id);
