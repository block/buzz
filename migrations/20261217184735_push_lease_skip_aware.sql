-- NIP-PL `skip_aware`: an installation that presents a wake only from what
-- the relay would itself wake it for says so in its active lease, and only
-- then may relay-local skips (muted or unfollowed scopes, agents-only
-- messages) hold its wakes back. The relay stores the lease generation that
-- said so, and a lease counts as skip-aware only while that equals its
-- current `generation`. The matcher reads it with the lease, and the
-- send-time revalidation reads it through the generation fence.
--
-- Additive and expand-only: the running relay neither reads nor writes this
-- column, and it starts NULL, so no existing lease is skip-aware. A relay
-- built before this column renews a lease without touching it; the renewal
-- raises `generation`, so an earlier opt-in no longer counts.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE push_leases
    ADD COLUMN IF NOT EXISTS skip_aware_generation BIGINT;
