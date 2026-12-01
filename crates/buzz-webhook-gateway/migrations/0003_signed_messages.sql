CREATE TABLE webhook_gateway_signed_messages (
    integration_id UUID NOT NULL,
    delivery_id TEXT NOT NULL,
    subscription_id UUID NOT NULL,
    signed_event JSONB NOT NULL,
    PRIMARY KEY (integration_id, delivery_id, subscription_id)
);
