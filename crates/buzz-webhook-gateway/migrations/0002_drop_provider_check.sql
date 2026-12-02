SET LOCAL lock_timeout = '5s';

ALTER TABLE webhook_gateway_integrations
    DROP CONSTRAINT IF EXISTS webhook_gateway_integrations_provider_check;
