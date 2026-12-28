-- Forced activity resets (docs/buzz-v1-activity.md, Markers): the seq of the
-- actor's newest forced reset. An activity `since` read whose marker counter
-- is below it returns `reset`, once, since the fresh marker carries the newer
-- seq. A write that changes what kind of row a conversation is (a DM becoming
-- a channel) moves seq and sets this in its own transaction, so the reset is
-- ordered with the commit, not by time.
--
-- Additive and expand-only: the running relay neither reads nor writes the
-- column, and its constant default makes the change metadata-only.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE personal_read_accounts
    ADD COLUMN IF NOT EXISTS reset_seq BIGINT NOT NULL DEFAULT 0;
