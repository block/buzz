-- ── Channel directory ─────────────────────────────────────────────────────────
-- One row per channel, holding what a community-wide listing and the
-- community-wide uniqueness checks need: the channel's name, its type and
-- listing state, and its DM identity. It is a Home table: on a sharded
-- backend every row lives at the community's home key, while `channels` rows
-- live with their channels. The home key is implied by `community_id`, as for
-- the other home tables, so the row stores no home channel id.
--
-- Every column is a copy of the channel's row in `channels`. A writer of a
-- channel never sets them from its own inputs: it updates `channels`, then
-- upserts this row from the channel row it just wrote, in the same
-- transaction (`store/channel_directory.rs`). Upserting the whole row makes
-- every write self-repairing, and the same statement is what a backfill runs
-- for the rows that relays which do not write the directory left stale or
-- missing.
--
-- `listed_name` and `group_name` are the keys of the two name rules that
-- `channels` enforces today with partial unique indexes: lower(name) while the
-- channel is listed (open, not unlisted, a stream or forum, not deleted;
-- idx_channels_listed_name), and lower(name) while it is a group that is not
-- deleted (idx_channels_group_name); NULL otherwise. They are plain columns
-- so the same unique indexes work on a backend with no partial indexes.
-- `participant_hash` and `nip29_group_id` stay set on a deleted channel, as
-- the unique indexes on `channels` keep them.
--
-- There is no unique index yet. The rows are filled by a backfill after every
-- relay writes them, and until then a relay that does not write the
-- directory can leave a row stale (a renamed or deleted channel still holding
-- its old name). A unique index would turn that into refused writes.
-- Uniqueness stays with `channels` until the rows are filled and verified.
--
-- No triggers, functions or foreign keys. Community deletion purges the rows.

CREATE TABLE channel_directory (
    community_id     UUID NOT NULL,
    channel_id       UUID NOT NULL,
    name             VARCHAR(255) NOT NULL,
    channel_type     channel_type NOT NULL,
    visibility       channel_visibility NOT NULL,
    unlisted         BOOLEAN NOT NULL,
    archived_at      TIMESTAMPTZ,
    deleted_at       TIMESTAMPTZ,
    listed_name      VARCHAR(255),
    group_name       VARCHAR(255),
    participant_hash BYTEA,
    nip29_group_id   VARCHAR(255),
    PRIMARY KEY (community_id, channel_id)
);
