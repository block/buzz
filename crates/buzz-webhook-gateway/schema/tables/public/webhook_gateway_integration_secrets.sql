CREATE TABLE webhook_gateway_integration_secrets (
    id UUID PRIMARY KEY,
    integration_id UUID NOT NULL,
    secret_ciphertext BYTEA NOT NULL CHECK (octet_length(secret_ciphertext) BETWEEN 1 AND 4096),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ
);
CREATE INDEX webhook_gateway_integration_secrets_active ON webhook_gateway_integration_secrets (integration_id) WHERE expires_at IS NULL;
CREATE INDEX webhook_gateway_integration_secrets_expiry ON webhook_gateway_integration_secrets (expires_at) WHERE expires_at IS NOT NULL;
