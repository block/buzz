-- The artifact-sync recovery marker moves onto the channel. A channel
-- writer that changes a channel's access policy (visibility, TTL, unlisted)
-- or deletes it stamps `channels.artifact_policy_modified_at` in the same
-- statement. `artifact_sync_boundary` reads the newest of that column over
-- the community's channels and `communities.artifact_policy_modified_at`.
-- For one release the writers still stamp the community column too, so a
-- relay from before this column keeps seeing every change. A later release
-- stops that write, and one after it drops the column. The index for the
-- read is the next migration.
--
-- Additive and expand-only: a nullable column with no default (metadata
-- only). The running relay ignores it.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE channels ADD COLUMN IF NOT EXISTS artifact_policy_modified_at TIMESTAMPTZ;
