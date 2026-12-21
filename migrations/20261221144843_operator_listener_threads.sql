SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- Existing pairs predate watches. The constant default avoids rewriting their rows.
ALTER TABLE operator_listener_pubkeys
    ADD COLUMN registration_generation UUID NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000';
ALTER TABLE operator_listener_pubkeys
    ALTER COLUMN registration_generation SET DEFAULT gen_random_uuid();

CREATE TABLE operator_listener_threads (
    community_id UUID NOT NULL,
    listener_pubkey BYTEA NOT NULL CHECK (length(listener_pubkey) = 32),
    target_pubkey BYTEA NOT NULL CHECK (length(target_pubkey) = 32),
    channel_id UUID NOT NULL,
    root_event_id BYTEA NOT NULL CHECK (length(root_event_id) = 32),
    expires_at TIMESTAMPTZ NOT NULL,
    registration_generation UUID NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000',
    PRIMARY KEY (community_id, listener_pubkey, target_pubkey, channel_id, root_event_id)
);
CREATE INDEX operator_listener_threads_match
    ON operator_listener_threads (community_id, channel_id, root_event_id, expires_at);

ALTER TABLE operator_listener_outbox ADD COLUMN thread_root_event_id BYTEA
    CHECK (thread_root_event_id IS NULL OR length(thread_root_event_id) = 32),
    ADD COLUMN registration_generation UUID;

CREATE INDEX operator_listener_threads_expiry ON operator_listener_threads (expires_at, community_id);
