SET LOCAL lock_timeout = '5s';

ALTER TABLE webhook_gateway_integrations
    DROP CONSTRAINT webhook_gateway_integrations_delivery_mode_check,
    ADD CHECK (delivery_mode IN ('channel_subscriptions', 'caller_selects_channel', 'caller_selects_dm')),
    ADD COLUMN recipient_pubkey_expr TEXT CHECK (recipient_pubkey_expr IS NULL OR length(recipient_pubkey_expr) BETWEEN 1 AND 4096);
ALTER TABLE webhook_gateway_deliveries ADD COLUMN dm_snapshot JSONB;
ALTER TABLE webhook_gateway_messages ADD COLUMN dm_recipient TEXT;
