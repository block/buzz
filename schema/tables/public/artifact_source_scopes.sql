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
