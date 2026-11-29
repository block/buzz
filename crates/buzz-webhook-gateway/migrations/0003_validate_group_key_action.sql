SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '5min';

ALTER TABLE webhook_gateway_integrations
    VALIDATE CONSTRAINT webhook_gateway_integrations_group_key_action_check;
