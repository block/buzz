-- Groups: named lists of people, kept as channels of type 'group'. A group
-- is always open (anyone in the community reads its name, description and
-- members), only its owners and admins add people (admin_adds is always on),
-- and its members are people, never agents. Like a system channel it is
-- named-only: the relay leaves it out of queries unless a filter names the
-- channel or asks for groups with #t:["group"] on kinds 39000-39003.
--
-- Additive. The rollout risk is an older relay pod writing, not reading:
-- it does not know a group's rules, so while old and new pods run side by
-- side an old one can accept an edit that makes a group private, unlisted
-- or expiring, turns admin_adds off, or adds an agent. Finish the rollout
-- before people start creating groups, and do not roll the relay back past
-- this change while groups exist.
SET LOCAL lock_timeout = '5s';
ALTER TYPE channel_type ADD VALUE IF NOT EXISTS 'group';
