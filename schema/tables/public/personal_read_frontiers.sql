CREATE TABLE personal_read_frontiers (
    community_id UUID NOT NULL,
    actor BYTEA NOT NULL,
    channel_id UUID NOT NULL,
    root_id BYTEA NOT NULL DEFAULT ''::bytea CHECK (octet_length(root_id) IN (0, 32)),
    -- NULL: never read. The account's started_at is the floor.
    through_timestamp TIMESTAMPTZ,
    -- The message whose arrival is through_timestamp; NULL before 0058.
    through_message_id BYTEA CHECK (octet_length(through_message_id) = 32),
    -- 'default' or 'muted'; a thread also 'followed' (set_follow). No CHECK,
    -- so a new value needs no migration.
    state TEXT NOT NULL DEFAULT 'default',
    -- Manual unread; the next mark_through clears it.
    marked_unread BOOLEAN NOT NULL DEFAULT false,
    -- personal_read_accounts.seq at the actor's last write to this row.
    seq BIGINT NOT NULL DEFAULT 0,
    -- When the actor last posted here, was replied to or was tagged. A thread
    -- in the default state goes quiet 30 days after it. The epoch: followed
    -- with no engagement (set_follow), so an older relay's unread is not NULL.
    engaged_at TIMESTAMPTZ,
    -- The message the last "mark unread from here" that moved the position back
    -- named, and the position it moved it to; read only while through_timestamp
    -- is still that and through_message_id is NULL. 20261209170110, without a CHECK.
    unread_from_message_id BYTEA,
    unread_from_at TIMESTAMPTZ,
    -- When carry_unread flagged this scope unread. Distinct from marked_unread:
    -- carried thread marks expire with the 30-day activity window and never pin
    -- threads past it. 20261219190000.
    carried_unread_at TIMESTAMPTZ,
    PRIMARY KEY (community_id, actor, channel_id, root_id)
);
