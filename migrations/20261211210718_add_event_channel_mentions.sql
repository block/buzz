SET LOCAL lock_timeout = '5s';

-- Acceptance-time recipient evidence; never a source of read or mute state.
CREATE TABLE event_channel_mentions (
    community_id UUID NOT NULL,
    pubkey_hex VARCHAR(64) NOT NULL,
    event_id BYTEA NOT NULL,
    channel_id UUID NOT NULL,
    event_created_at TIMESTAMPTZ NOT NULL,
    received_at TIMESTAMPTZ NOT NULL,
    root_id BYTEA,
    audience TEXT NOT NULL,
    PRIMARY KEY (community_id, pubkey_hex, event_id)
);
CREATE INDEX idx_event_channel_mentions_recipient_arrival
    ON event_channel_mentions (community_id, pubkey_hex, received_at DESC, event_id);
CREATE INDEX idx_event_channel_mentions_event
    ON event_channel_mentions (community_id, event_id);
CREATE INDEX idx_event_channel_mentions_channel
    ON event_channel_mentions (community_id, channel_id);
