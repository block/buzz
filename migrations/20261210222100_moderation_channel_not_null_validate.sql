-- Contract for the home channel id, step 2 of 3. Validate separately from the
-- write-blocking DDL: VALIDATE CONSTRAINT scans each table under SHARE UPDATE
-- EXCLUSIVE, so moderation reads and writes continue while it runs.
--
-- This step fails closed. A row that still stores NULL (the
-- moderation.home_channel.v1 backfill has not completed, or a community's
-- deletion is not finished) makes it error, and nothing changes.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '5min';

ALTER TABLE moderation_reports VALIDATE CONSTRAINT moderation_reports_channel_id_not_null;
ALTER TABLE moderation_actions VALIDATE CONSTRAINT moderation_actions_channel_id_not_null;
