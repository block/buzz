SET LOCAL lock_timeout = '5s';

CREATE TABLE webhook_gateway_delivery_quotas (
    integration_id UUID PRIMARY KEY,
    minute BIGINT NOT NULL,
    attempts BIGINT NOT NULL CHECK (attempts > 0)
);
