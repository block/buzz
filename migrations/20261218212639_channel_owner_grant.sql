SET LOCAL lock_timeout = '5s';

-- A relay operator makes a person an owner of a channel. The grant is a
-- direct staff action that is finished when it commits: the action row is
-- written as succeeded, so the enforcement recovery worker never claims it,
-- and a `channel_owner_grant_notice` outbox item publishes the roster and
-- the channel notice.
--
-- grant_prior_role: the receiver's active role before the grant, replayed on
--   retry; NULL when they had no seat.
-- grant_channel_name: the name a by-name request gave, so its retry still
--   replays after a rename; NULL for a by-id request.
-- grant_notice_event_id, grant_receiver_event_id: the kind:40099 and
--   kind:44100 the first delivery stored, so a redelivery republishes them
--   instead of signing new ones; NULL until then.
-- grant_pending_publishes: written with those ids, the publishes still owed
--   to Redis as bits (1 metadata 39000, 2 admins 39001, 4 members 39002,
--   8 channel notice, 16 receiver 44100); a retry sends only these and
--   clears the ones that succeed. NULL until then.
--
-- The checks are added NOT VALID, so no table is scanned under these
-- write-blocking locks; the next migration validates them.

ALTER TABLE relay_admin_actions
    ADD COLUMN grant_prior_role TEXT,
    ADD COLUMN grant_channel_name TEXT,
    ADD COLUMN grant_notice_event_id BYTEA,
    ADD COLUMN grant_receiver_event_id BYTEA,
    ADD COLUMN grant_pending_publishes SMALLINT,
    ADD CONSTRAINT relay_admin_actions_grant_prior_role_check
        CHECK (grant_prior_role IS NULL OR grant_prior_role IN ('admin', 'member', 'guest', 'bot', 'writer'))
        NOT VALID,
    DROP CONSTRAINT relay_admin_actions_direct_shape,
    ADD CONSTRAINT relay_admin_actions_direct_shape CHECK (
        report_id IS NOT NULL
        OR (action = 'ban' AND enforcement_target_pubkey IS NOT NULL
            AND timeout_secs IS NULL AND timeout_until IS NULL)
        OR (action = 'timeout' AND enforcement_target_pubkey IS NOT NULL
            AND timeout_secs IS NOT NULL AND timeout_until IS NOT NULL)
        OR (action = 'delete' AND enforcement_target_event_id IS NOT NULL
            AND enforcement_target_pubkey IS NOT NULL
            AND timeout_secs IS NULL AND timeout_until IS NULL)
        OR (action = 'channel_owner_grant' AND enforcement_target_pubkey IS NOT NULL
            AND enforcement_channel_id IS NOT NULL
            AND timeout_secs IS NULL AND timeout_until IS NULL)
    ) NOT VALID;

ALTER TABLE moderation_actions
    DROP CONSTRAINT moderation_actions_action_check,
    ADD CONSTRAINT moderation_actions_action_check CHECK (action IN (
        'delete_message', 'kick', 'ban', 'unban',
        'timeout', 'untimeout', 'dismiss_report', 'escalate',
        'resolve:delete', 'resolve:kick', 'resolve:ban',
        'resolve:timeout', 'channel_owner_grant')) NOT VALID;
