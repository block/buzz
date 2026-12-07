SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- Per-community members-only admission. OR'd with BUZZ_REQUIRE_RELAY_MEMBERSHIP,
-- which stays a deployment-wide floor.
ALTER TABLE communities
    ADD COLUMN require_relay_membership BOOLEAN NOT NULL DEFAULT false;
