CREATE TABLE artifact_source_bindings (
    community_id UUID NOT NULL,
    artifact_id UUID NOT NULL,
    event_id BYTEA NOT NULL CHECK (length(event_id) = 32),
    scope_id UUID NOT NULL,
    resource BYTEA NOT NULL CHECK (length(resource) = 32),
    source TEXT NOT NULL CHECK (octet_length(source) BETWEEN 1 AND 1024),
    worker BYTEA NOT NULL CHECK (length(worker) = 32),
    route_channel UUID NOT NULL,
    route_root BYTEA CHECK (length(route_root) = 32),
    archived BOOLEAN NOT NULL,
    PRIMARY KEY (community_id, artifact_id)
);
CREATE INDEX artifact_source_bindings_inventory
    ON artifact_source_bindings (community_id, scope_id, artifact_id);
CREATE INDEX artifact_source_bindings_resource
    ON artifact_source_bindings (community_id, scope_id, resource, artifact_id);
