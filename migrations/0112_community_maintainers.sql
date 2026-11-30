-- Community maintainers, the channel creation policy and official channels.
-- `relay_members.grants` holds the grants (maintainer, moderator) owners and
-- admins appoint with kind:9034, separately from `role`. The relay validates
-- grant names. `communities.channel_creation` is set with kind:9037:
-- 'members' (every member may create shared channels) or 'maintainers'
-- (only owners, admins and maintainers may). `channels.official` is set with
-- kind:9002 ["official", ...] and published in kind:39000 while the channel
-- is open, listed and unarchived. Constant defaults fill existing rows
-- without a table rewrite and keep today's behavior: no grants, every member
-- may create, nothing is official.
SET LOCAL lock_timeout = '5s';

ALTER TABLE relay_members
    ADD COLUMN grants TEXT[] NOT NULL DEFAULT '{}';

ALTER TABLE communities
    ADD COLUMN channel_creation TEXT NOT NULL DEFAULT 'members';

ALTER TABLE channels
    ADD COLUMN official BOOLEAN NOT NULL DEFAULT false;
