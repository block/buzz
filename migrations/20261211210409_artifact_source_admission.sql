SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE artifact_source_scopes (
    community_id UUID NOT NULL,
    scope_id UUID NOT NULL,
    owner BYTEA NOT NULL CHECK (length(owner) = 32),
    channel_id UUID NOT NULL,
    namespace TEXT NOT NULL,
    artifact_type TEXT NOT NULL,
    admission_epoch UUID NOT NULL,
    complete BOOLEAN NOT NULL DEFAULT false,
    coverage_generation BIGINT NOT NULL DEFAULT 0,
    generation BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (community_id, scope_id),
    UNIQUE (community_id, owner, artifact_type, channel_id, namespace)
);


CREATE TABLE artifact_source_operations (
    community_id UUID NOT NULL,
    scope_id UUID NOT NULL,
    operation_id UUID NOT NULL,
    resource BYTEA NOT NULL CHECK (length(resource) = 32),
    sweep BOOLEAN NOT NULL,
    artifact_id UUID,
    released BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (community_id, scope_id, operation_id)
);
CREATE UNIQUE INDEX artifact_source_operations_held
    ON artifact_source_operations (community_id, scope_id, resource) WHERE NOT released;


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
