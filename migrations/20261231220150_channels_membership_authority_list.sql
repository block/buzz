-- The id of the member list (kind:39002, NIP-MA) the relay last accepted for
-- the channel from its membership authority: the channel's current list, and,
-- while NULL, the fact that the authority has signed none yet. The creator of a
-- private authority channel reads its kind:39000 until the first list, and a
-- reader of an access lookup must learn that from the channel row itself: a
-- statement that names `events` takes a lock on it when it is planned, so one
-- query of a reader's access would wait behind any lock on `events`.
-- Set by the write that accepts a list, which a later change in the same stack
-- adds (`Db::apply_authority_list`); until then it stays NULL. Never cleared:
-- a list taken down is still the first list. Nullable with no default, so this
-- is a metadata-only change and existing rows need no backfill: no relay
-- without this column accepts an authority's list. Older relays never write or
-- read it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channels ADD COLUMN IF NOT EXISTS membership_authority_list_id BYTEA;
