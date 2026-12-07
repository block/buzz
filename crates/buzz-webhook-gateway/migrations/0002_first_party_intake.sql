SET LOCAL lock_timeout = '5s';
ALTER TABLE webhook_gateway_integrations ADD COLUMN first_party BOOLEAN NOT NULL DEFAULT FALSE;
