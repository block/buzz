-- When a member's hidden DM last came back: a new message or a re-open
-- cleared `hidden_at`. A `/buzz/v1` `since` read compares it to report the
-- conversation, whose totals now count again. Per member, so no other member
-- learns of the hide. Nullable column that older relays never write or read;
-- metadata-only change that locks the table only for the catalog update.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channel_members ADD COLUMN IF NOT EXISTS unhidden_at TIMESTAMPTZ;
