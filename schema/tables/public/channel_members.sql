-- ── Channel members ───────────────────────────────────────────────────────────
-- Conformance: "Channels and channel membership". PK leads with community_id.

CREATE TABLE channel_members (
    community_id UUID NOT NULL,
    channel_id  UUID NOT NULL,
    pubkey      BYTEA NOT NULL,
    role        member_role NOT NULL DEFAULT 'member',
    joined_at   TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    invited_by  BYTEA,
    removed_at  TIMESTAMPTZ,
    removed_by  BYTEA,
    hidden_at   TIMESTAMPTZ,
    -- When `hidden_at` was last cleared (the DM came back), for `/buzz/v1`
    -- `since` reads. NULL when never cleared.
    unhidden_at TIMESTAMPTZ,
    sync_modified_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    member_since TIMESTAMPTZ,
    PRIMARY KEY (community_id, channel_id, pubkey)
);

CREATE INDEX idx_channel_members_pubkey ON channel_members (community_id, pubkey)
    WHERE removed_at IS NULL;
-- A person's active channels with their role, read from the index alone
-- (MEMBER_CHANNELS_SQL in crates/buzz-db/src/store/channel_members.rs).
CREATE INDEX idx_channel_members_pubkey_channel ON channel_members (community_id, pubkey, channel_id, role)
    WHERE removed_at IS NULL;
CREATE INDEX idx_channel_members_active ON channel_members (community_id, channel_id, pubkey)
    WHERE removed_at IS NULL AND role <> 'writer';
CREATE INDEX channel_members_sync ON channel_members (community_id, pubkey, sync_modified_at, channel_id);
