-- Membership authority (NIP-MA): what a channel keeps about the lists it
-- accepted, for a channel that changes authorities.
--
-- `removed` is the keys the list dropped from the membership before it, other
-- than a key that was a `writer` when it went: the keys that read the list for
-- that reason once it is no longer the current one.
--
-- `blocked` is the keys the list names as a `writer`, and the keys it removed
-- while they were one. A writer reads nothing of the channel, the list
-- included, so such a key is left out of the readers the list's `members`,
-- `removed` and the channel's authority would otherwise give it.
--
-- `handoff` marks a list that handed the channel to another key or back to the
-- relay. The relay serves such a list for as long as it keeps the channel, so
-- a reader that missed the handoff can follow it, and keeps its row for as
-- long: pruning leaves it. The row stops being a handoff when the outgoing key
-- publishes again and its newer list replaces the handoff list.
--
-- `readers_known` says whether `removed` and `blocked` were recorded for the
-- list. A row written before these columns existed (by a relay that stored
-- only the key set) has the default, FALSE, and the reader then falls back to
-- the rule that relay applied (the channel's membership rows) instead of
-- treating the empty defaults as "nobody is blocked". New rows say TRUE. No
-- backfill: the reader handles the old rows.
--
-- Constant defaults on a table nothing reads yet: a metadata-only change, no
-- backfill, and older relays never write or read these columns.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE membership_authority_lists
    ADD COLUMN IF NOT EXISTS removed BYTEA[] NOT NULL DEFAULT '{}',
    ADD COLUMN IF NOT EXISTS handoff BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS blocked BYTEA[] NOT NULL DEFAULT '{}',
    ADD COLUMN IF NOT EXISTS readers_known BOOLEAN NOT NULL DEFAULT FALSE;
