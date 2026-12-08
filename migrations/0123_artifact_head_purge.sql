-- NIP-AR purge state and creator independent of event retention.
-- Additive: the deployed relay ignores both columns. Its inserts leave
-- `creator` NULL, and the purge path then falls back to the stored creation
-- revision. The deployed relay cannot recognize a purged head, so the purge
-- check fails its restore of one instead of reviving it. NOT VALID checks
-- still bind every new write; they skip the scan of existing rows under this
-- write-blocking DDL, and 0124 validates them.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';
ALTER TABLE artifact_heads
    ADD COLUMN creator BYTEA,
    ADD COLUMN purged BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT artifact_heads_creator_check
        CHECK (creator IS NULL OR octet_length(creator) = 32) NOT VALID,
    ADD CONSTRAINT artifact_heads_purged_is_deleted
        CHECK (NOT purged OR deleted) NOT VALID;
