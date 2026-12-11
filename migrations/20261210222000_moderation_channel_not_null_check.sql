-- Contract for the home channel id, step 1 of 3: moderation_reports.channel_id and
-- moderation_actions.channel_id become NOT NULL. A row with no channel stores
-- the nil UUID (the home channel id) instead of NULL.
--
-- Required stop: every relay pod, job and rollback target must run the writer
-- release that stores the nil UUID before this runs. An older relay writes
-- NULL and fails once the columns are NOT NULL.
--
-- Then run the moderation.home_channel.v1 backfill to `completed`. This
-- step only adds the checks, without a table scan under ACCESS EXCLUSIVE.
-- 20261210222100 validates them and fails, with the table unchanged, if the
-- backfill has not run; 20261210222200 sets NOT NULL from them.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE moderation_reports
    ADD CONSTRAINT moderation_reports_channel_id_not_null CHECK (channel_id IS NOT NULL) NOT VALID;
ALTER TABLE moderation_actions
    ADD CONSTRAINT moderation_actions_channel_id_not_null CHECK (channel_id IS NOT NULL) NOT VALID;
