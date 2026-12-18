CREATE TABLE nip_fi_virtual_replays (
    community_id UUID NOT NULL,
    event_id BYTEA NOT NULL CHECK (length(event_id) = 32),
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (community_id, event_id)
);

CREATE INDEX idx_nip_fi_virtual_replays_expiry
    ON nip_fi_virtual_replays (community_id, expires_at);
