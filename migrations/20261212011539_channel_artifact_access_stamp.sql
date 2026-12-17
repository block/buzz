-- When a channel last gave readers access it did not give before: it was
-- opened, listed, or lost its TTL. Artifact sync replays that channel's
-- current artifacts to its readers. Older relays never write or read it.
-- Constant default, so this is a metadata-only change with no table rewrite,
-- and existing rows need no backfill: 'epoch' means no recorded gain.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channels ADD COLUMN IF NOT EXISTS artifact_access_modified_at TIMESTAMPTZ NOT NULL DEFAULT 'epoch';
