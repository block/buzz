-- When an archived channel was last restored (`archived_at` cleared). A
-- `/buzz/v1` `since` read compares it to report the channel, whose unread
-- conversations, threads and mentions now count again. Nullable column that
-- older relays never write or read; metadata-only change that locks the table
-- only for the catalog update.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channels ADD COLUMN IF NOT EXISTS unarchived_at TIMESTAMPTZ;
