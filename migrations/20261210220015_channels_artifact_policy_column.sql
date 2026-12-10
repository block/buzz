-- The artifact-sync recovery marker moves onto the channel. A channel
-- writer that changes a channel's access policy (visibility, TTL, unlisted)
-- or deletes it stamps `channels.artifact_policy_modified_at` in the same
-- statement, so the write touches one channel and no longer locks the
-- community row. `artifact_sync_boundary` reads the newest of that column
-- over the community's channels and `communities.artifact_policy_modified_at`,
-- which older relays still write during a rolling deploy. The index for that
-- read is the next migration.
--
-- Additive and expand-only: a nullable column with no default (metadata
-- only). The running relay ignores it. The `communities` column stays until
-- a later contract release.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE channels ADD COLUMN IF NOT EXISTS artifact_policy_modified_at TIMESTAMPTZ;
