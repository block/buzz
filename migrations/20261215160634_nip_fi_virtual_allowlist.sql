SET LOCAL lock_timeout = '5s';

ALTER TABLE communities
    ADD COLUMN nip_fi_allowlist_enabled BOOLEAN NOT NULL DEFAULT false;

ALTER TABLE scheduled_sends ADD COLUMN virtual_grant_generation BIGINT;

CREATE SEQUENCE nip_fi_virtual_grant_generation AS BIGINT;

CREATE TABLE nip_fi_virtual_grants (
    community_id UUID NOT NULL,
    pubkey BYTEA NOT NULL CHECK (length(pubkey) = 32),
    -- NULL while the operator switch is off, preserving the community's list.
    generation BIGINT CHECK (generation > 0),
    PRIMARY KEY (community_id, pubkey)
);

CREATE TABLE nip_fi_virtual_replays (
    community_id UUID NOT NULL,
    event_id BYTEA NOT NULL CHECK (length(event_id) = 32),
    expires_at BIGINT NOT NULL,
    PRIMARY KEY (community_id, event_id)
);

CREATE INDEX idx_nip_fi_virtual_replays_expiry
    ON nip_fi_virtual_replays (community_id, expires_at);

ALTER TABLE agent_grant_admissions ADD COLUMN virtual_grant_generation BIGINT;

CREATE INDEX idx_scheduled_sends_pending_virtual_grant
    ON scheduled_sends (community_id, author, schedule_id)
    WHERE state = 'pending' AND virtual_grant_generation IS NOT NULL;

CREATE INDEX idx_agent_grant_admissions_active_virtual_grant
    ON agent_grant_admissions (community_id, event_id)
    WHERE NOT disabled AND virtual_grant_generation IS NOT NULL;
