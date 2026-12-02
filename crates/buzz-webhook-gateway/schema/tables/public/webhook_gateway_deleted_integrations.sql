CREATE TABLE webhook_gateway_deleted_integrations (
    id UUID PRIMARY KEY,
    community_host TEXT NOT NULL,
    owner_pubkey TEXT NOT NULL
);
