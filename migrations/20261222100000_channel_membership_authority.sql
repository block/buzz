-- The key that signs a channel's member list (NIP-MA), as a 32-byte x-only
-- key like `created_by`. NULL for an ordinary channel, whose membership the
-- relay decides. Set once when the channel is created and never changed.
-- Nullable with no default, so this is a metadata-only change and existing
-- rows need no backfill. Older relays never write or read it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channels ADD COLUMN IF NOT EXISTS membership_authority BYTEA;
