-- Validate the channel owner grant checks added NOT VALID by the previous
-- migration. VALIDATE CONSTRAINT scans under SHARE UPDATE EXCLUSIVE, so
-- reads and writes of both tables continue while it runs.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '5min';

ALTER TABLE relay_admin_actions VALIDATE CONSTRAINT relay_admin_actions_grant_prior_role_check;
ALTER TABLE relay_admin_actions VALIDATE CONSTRAINT relay_admin_actions_direct_shape;
ALTER TABLE moderation_actions VALIDATE CONSTRAINT moderation_actions_action_check;
