SET LOCAL lock_timeout = '5s';

CREATE TABLE webhook_gateway_channel_name_bindings (
    community_host TEXT NOT NULL,
    integration_id UUID NOT NULL,
    agent TEXT NOT NULL,
    channel_name TEXT NOT NULL,
    channel_id UUID NOT NULL,
    PRIMARY KEY (community_host, integration_id, agent, channel_name)
);
