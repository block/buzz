-- The channel creation policy. `communities.channel_creation` is set with
-- kind:9037: 'members' (every member may create shared channels) or
-- 'maintainers' (only owners, admins and maintainers may). The constant
-- default fills existing rows without a table rewrite and keeps today's
-- behavior: every member may create.
SET LOCAL lock_timeout = '5s';

ALTER TABLE communities
    ADD COLUMN channel_creation TEXT NOT NULL DEFAULT 'members';
