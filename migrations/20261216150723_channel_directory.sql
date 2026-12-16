-- The channel directory: one row per channel with the facts that decide its
-- name, its DM identity and whether it is listed; see
-- schema/tables/public/channel_directory.sql. A new, empty table with no
-- unique index. This release writes it in the transaction of every channel
-- create, rename, visibility change, archive, delete and DM identity change;
-- nothing reads it yet. The backfill that fills the rows older relays wrote,
-- and the unique indexes that make it the owner of name and DM uniqueness,
-- are separate, later steps.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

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
