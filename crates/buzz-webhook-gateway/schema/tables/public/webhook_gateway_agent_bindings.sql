CREATE TABLE webhook_gateway_agent_bindings (
    integration_id uuid PRIMARY KEY,
    agent_pubkey text NOT NULL UNIQUE,
    owner_pubkey text,
    owner_channel_id uuid,
    CONSTRAINT webhook_gateway_one_owner CHECK (num_nonnulls(owner_pubkey, owner_channel_id) = 1)
);
