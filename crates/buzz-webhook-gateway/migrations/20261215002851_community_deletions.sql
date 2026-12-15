SET LOCAL lock_timeout = '5s';

CREATE TABLE webhook_gateway_community_deletions (
    community_host TEXT PRIMARY KEY CHECK (community_host = lower(community_host) AND length(community_host) BETWEEN 1 AND 253),
    operation_id UUID NOT NULL UNIQUE
);
