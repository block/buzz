-- The community's landing channel, its custom welcome message and title, and
-- the relay's record of leaving a community without one.
--
-- Only a relay owner or admin sets the designation, with kind:9002
-- ["landing", "true"] on the channel, and the welcome text with
-- ["welcome", text] and ["welcome_title", text]. One row per community holds
-- the designation, so "exactly one landing channel" holds by construction and
-- a move is a single-row update. NIP-11 `landing_channel` is the
-- authoritative read; the landing channel's kind:39000 carries a bare
-- `landing` tag (and `welcome` / `welcome_title` when customized) as a
-- projection. NULL text means the client's default.
--
-- With no designation, the relay adopts `general` or the oldest default
-- channel, and creates `general` only in a community with no open stream.
-- A community that has open streams but none to adopt is left without a
-- landing channel: `landing_settled_at` records when the relay decided that,
-- so later admissions skip the adoption reads.
--
-- Every column is nullable with no default, so existing rows need no rewrite
-- and the deployed relay, which never reads them, is unaffected.
SET LOCAL lock_timeout = '5s';

ALTER TABLE communities
    ADD COLUMN landing_channel_id UUID,
    ADD COLUMN welcome_message TEXT,
    ADD COLUMN welcome_title TEXT,
    ADD COLUMN landing_settled_at TIMESTAMPTZ;
