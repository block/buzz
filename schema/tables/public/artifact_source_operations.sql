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
