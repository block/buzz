-- Community grants. `relay_members.grants` holds the grants (maintainer,
-- moderator) owners and admins appoint with kind:9034, separately from
-- `role`. The relay validates grant names. The constant default fills
-- existing rows without a table rewrite: nobody holds a grant.
SET LOCAL lock_timeout = '5s';

ALTER TABLE relay_members
    ADD COLUMN grants TEXT[] NOT NULL DEFAULT '{}';
