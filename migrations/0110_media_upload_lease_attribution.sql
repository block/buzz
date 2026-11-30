-- A nullable uploader preserves compatibility with older serving writers.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';
ALTER TABLE community_serving_write_leases
    ADD COLUMN actor_pubkey BYTEA CHECK (actor_pubkey IS NULL OR octet_length(actor_pubkey) = 32);
