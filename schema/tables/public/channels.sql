-- ── Channels ──────────────────────────────────────────────────────────────────
-- Conformance: "Channels and channel membership". `community_id` immutable.
-- Channel UUIDs stay valid wire identifiers, but they are NOT globally unique:
-- the PK is `(community_id, id)`, so the same UUID may legitimately exist in two
-- communities (conformance lists "same channel UUID collision in two
-- communities" as a required isolation test). Handlers always carry `ctx`, so
-- `(ctx.community, h)` names exactly one channel; a client-supplied `h` can
-- never reach another community's channel.

CREATE TABLE channels (
    id              UUID NOT NULL DEFAULT gen_random_uuid(),
    community_id    UUID NOT NULL,
    name            VARCHAR(255) NOT NULL,
    channel_type    channel_type NOT NULL DEFAULT 'stream',
    visibility      channel_visibility NOT NULL DEFAULT 'open',
    description     TEXT,
    canvas          TEXT,
    created_by      BYTEA NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    archived_at     TIMESTAMPTZ,
    -- When `archived_at` was last cleared (the channel was restored), for
    -- `/buzz/v1` `since` reads. NULL when never restored.
    unarchived_at   TIMESTAMPTZ,
    deleted_at      TIMESTAMPTZ,
    nip29_group_id  VARCHAR(255),
    topic_required  BOOLEAN NOT NULL DEFAULT FALSE,
    max_members     INT,
    topic           TEXT,
    topic_set_by    BYTEA,
    topic_set_at    TIMESTAMPTZ,
    purpose         TEXT,
    purpose_set_by  BYTEA,
    purpose_set_at  TIMESTAMPTZ,
    participant_hash BYTEA,
    ttl_seconds     INT,
    ttl_deadline    TIMESTAMPTZ,
    -- Labels, published as ["t", <label>] after the channel type tag on the
    -- relay-signed group-state events. The relay validates their shape.
    labels          TEXT[] NOT NULL DEFAULT '{}'
        CONSTRAINT channels_labels_bounded CHECK (cardinality(labels) <= 8),
    join_role       TEXT NOT NULL DEFAULT 'member'
        CHECK (join_role IN ('member', 'guest')),
    -- An unlisted open channel is readable and joinable by id but left out of
    -- channel listings for non-members. Matters only while the channel is open.
    unlisted        BOOLEAN NOT NULL DEFAULT FALSE,
    auto_join       BOOLEAN NOT NULL DEFAULT false,
    -- Only owners and admins may add people; nobody may join on their own.
    admin_adds      BOOLEAN NOT NULL DEFAULT FALSE,
    -- Groups only: whether a message may mention the group with a `g` tag,
    -- and the lowercase `[a-z0-9-]` handle people type after `@`.
    mentionable     BOOLEAN NOT NULL DEFAULT FALSE,
    handle          VARCHAR(64),
    -- Last access gain (opened, listed, or TTL cleared). Artifact sync replays
    -- the channel's current artifacts to readers after it moves.
    artifact_access_modified_at TIMESTAMPTZ NOT NULL DEFAULT 'epoch',
    -- Last loss of broad listed access, explicit open access, and member
    -- access when a permanent channel becomes temporary, respectively.
    artifact_listed_access_lost_at TIMESTAMPTZ,
    artifact_open_access_lost_at TIMESTAMPTZ,
    artifact_member_access_lost_at TIMESTAMPTZ,
    -- The key that signs this channel's member list (NIP-MA), 32-byte x-only
    -- like `created_by`. NULL for an ordinary channel. Set when the channel is
    -- created or by an owner's upgrade list, changed or cleared by a handoff
    -- list, never by a settings event; every membership rule keys on it.
    membership_authority BYTEA,
    -- The id of the member list (kind:39002) the relay last accepted for the
    -- channel from its authority; NULL until the first one, and never cleared
    -- (a list taken down is still the first list). Read by the grants that need
    -- "no list yet" or "this is the current list" without touching `events`.
    -- Created by migration 20261231220150.
    membership_authority_list_id BYTEA,
    PRIMARY KEY (community_id, id),
    CONSTRAINT chk_channels_id_not_nil CHECK (id <> '00000000-0000-0000-0000-000000000000'::uuid)
);

-- nip29 group id and DM participant hash are unique WITHIN a community, not globally.
CREATE UNIQUE INDEX idx_channels_nip29_group ON channels (community_id, nip29_group_id)
    WHERE nip29_group_id IS NOT NULL;
CREATE UNIQUE INDEX idx_channels_dm_hash ON channels (community_id, participant_hash)
    WHERE participant_hash IS NOT NULL;
CREATE INDEX idx_channels_community_type ON channels (community_id, channel_type);
CREATE INDEX idx_channels_community_visibility ON channels (community_id, visibility);
CREATE INDEX idx_channels_artifact_access_loss ON channels
    (community_id, GREATEST(artifact_listed_access_lost_at, artifact_open_access_lost_at, artifact_member_access_lost_at))
    WHERE GREATEST(artifact_listed_access_lost_at, artifact_open_access_lost_at, artifact_member_access_lost_at) IS NOT NULL;
-- Artifact sync reads channels deleted, or given to readers, inside a window.
CREATE INDEX idx_channels_deleted ON channels (community_id, deleted_at)
    WHERE deleted_at IS NOT NULL;
CREATE INDEX idx_channels_artifact_access_gain ON channels (community_id, artifact_access_modified_at)
    WHERE artifact_access_modified_at > 'epoch';
CREATE INDEX idx_channels_created_by ON channels (community_id, created_by);
CREATE INDEX idx_channels_ttl_expiry ON channels (ttl_deadline)
    WHERE ttl_seconds IS NOT NULL AND archived_at IS NULL AND deleted_at IS NULL;
-- Tenant-independent channel-id → community lookups (Db::communities_of_channels,
-- Db::community_of_channel) carry no community_id predicate, so no
-- community_id-leading index can serve them. Covering + partial: index-only scan.
-- Not UNIQUE — the same channel id may exist under more than one community.
CREATE INDEX idx_channels_id_live ON channels (id) INCLUDE (community_id)
    WHERE deleted_at IS NULL;
-- Two listed channels in a community never share a name, ignoring case. A
-- listed channel is an open, not unlisted stream or forum that is not deleted;
-- an archived one still counts. Created by migration 0083; the relay maps a
-- refused write to ChannelNameTaken (LISTED_NAME_INDEX in
-- crates/buzz-db/src/store/channel.rs).
CREATE UNIQUE INDEX idx_channels_listed_name ON channels (community_id, lower(name))
    WHERE visibility = 'open' AND NOT unlisted
      AND channel_type IN ('stream', 'forum') AND deleted_at IS NULL;
-- Two groups in a community never share a name, ignoring case; an archived
-- group still holds its name. A group may share a listed channel's name.
-- Created by migration 0122; the relay maps a refused write to
-- GroupNameTaken (GROUP_NAME_INDEX in crates/buzz-db/src/store/channel.rs).
CREATE UNIQUE INDEX idx_channels_group_name ON channels (community_id, lower(name))
    WHERE channel_type = 'group' AND deleted_at IS NULL;
-- Two groups in a community never share a handle; an archived group keeps
-- its handle. Handles are stored lowercase. Created by migration
-- 20261215152500; the relay maps a refused write to GroupHandleTaken
-- (GROUP_HANDLE_INDEX in crates/buzz-db/src/store/channel.rs).
CREATE UNIQUE INDEX idx_channels_group_handle ON channels (community_id, handle)
    WHERE channel_type = 'group' AND handle IS NOT NULL AND deleted_at IS NULL;
-- Effective default channels (open, unarchived, flagged streams without
-- admin_adds), read on every AUTH to a community that does not require relay
-- membership. Partial, so it holds only flagged rows. Created by migration
-- 20261209192103; must match list_auto_join_channels and
-- list_never_joined_auto_join_channels in crates/buzz-db/src/store/channel.rs.
CREATE INDEX idx_channels_auto_join ON channels (community_id)
    WHERE auto_join AND NOT admin_adds AND channel_type = 'stream'
      AND visibility = 'open' AND archived_at IS NULL AND deleted_at IS NULL;
-- The channels that name a membership authority (NIP-MA): the lookup of the
-- channels whose kind:39000 or member list (kind:39002) a user reads as the
-- authority (`Db::group_metadata_channels`, `Db::member_list_grants`).
-- Partial, so it holds only those rows.
-- Created by migration 20261231220100.
CREATE INDEX idx_channels_membership_authority ON channels (community_id, membership_authority)
    WHERE membership_authority IS NOT NULL AND deleted_at IS NULL;
