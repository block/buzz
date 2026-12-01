CREATE TABLE webhook_gateway_user_proofs (
    event_id text PRIMARY KEY,
    seen_at timestamptz NOT NULL
);
CREATE INDEX webhook_gateway_user_proofs_seen_at ON webhook_gateway_user_proofs (seen_at);

CREATE TABLE webhook_gateway_agent_bindings (
    integration_id uuid PRIMARY KEY,
    agent_pubkey text NOT NULL UNIQUE,
    owner_pubkey text,
    owner_channel_id uuid,
    CONSTRAINT webhook_gateway_one_owner CHECK (num_nonnulls(owner_pubkey, owner_channel_id) = 1)
);
