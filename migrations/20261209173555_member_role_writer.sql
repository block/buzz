-- Write-only channel members: `writer` can post in a channel and cannot read
-- it. Additive: a new enum value that nothing stores until a relay with this
-- release accepts it from an owner or admin. `ADD VALUE` may run in a
-- transaction because nothing here uses the new value.
--
-- Deploy this release to every relay before any channel grants `writer`. An
-- older relay cannot tell a writer from a member, so it would let a writer read.
-- Do not roll the relay back past this change while `writer` rows exist, for
-- the same reason.
SET LOCAL lock_timeout = '5s';
ALTER TYPE member_role ADD VALUE IF NOT EXISTS 'writer';
