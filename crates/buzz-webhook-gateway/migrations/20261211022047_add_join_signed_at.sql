SET LOCAL lock_timeout = '5s';

ALTER TABLE webhook_gateway_messages ADD COLUMN join_signed_at TIMESTAMPTZ;
