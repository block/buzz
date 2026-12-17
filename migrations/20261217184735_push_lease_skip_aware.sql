-- NIP-PL `skip_aware`: an installation that presents a wake only from what
-- the relay would itself wake it for says so in its active lease, and only
-- then may relay-local skips (muted or unfollowed scopes, agents-only
-- messages) hold its wakes back. The matcher reads it with the lease, and the
-- send-time revalidation reads it through the generation fence.
--
-- Additive and expand-only: the running relay neither reads nor writes this
-- column, and the constant default keeps every existing lease, and every lease
-- an older relay inserts, at false: no skips for it. An older relay's renewal
-- of an existing row leaves the column as it was.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE push_leases
    ADD COLUMN IF NOT EXISTS skip_aware BOOLEAN NOT NULL DEFAULT FALSE;
