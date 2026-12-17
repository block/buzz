-- Contract for the home channel id, step 3 of 3. Requires every relay pod and job to run
-- the writer release that stores the nil UUID (see 20261210222000).
--
-- SET NOT NULL uses the check validated in 20261210222100 and skips the table
-- scan. Each statement takes ACCESS EXCLUSIVE on its table; fail the
-- deployment rather than queue relay reads and writes behind a long holder.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE moderation_reports ALTER COLUMN channel_id SET NOT NULL;
ALTER TABLE moderation_reports DROP CONSTRAINT moderation_reports_channel_id_not_null;
ALTER TABLE moderation_actions ALTER COLUMN channel_id SET NOT NULL;
ALTER TABLE moderation_actions DROP CONSTRAINT moderation_actions_channel_id_not_null;
