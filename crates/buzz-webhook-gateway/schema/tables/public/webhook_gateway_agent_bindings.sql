CREATE TABLE webhook_gateway_agent_bindings (
    integration_id uuid PRIMARY KEY,
    agent_pubkey text NOT NULL UNIQUE,
    owner_pubkey text NOT NULL
);
