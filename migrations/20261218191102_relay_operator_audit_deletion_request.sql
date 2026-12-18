SET LOCAL lock_timeout = '5s';

-- Links a role revocation to the approved user-deletion request whose
-- purge_global stage made it. NULL for operator API and offline removals.
ALTER TABLE relay_operator_audit ADD COLUMN deletion_request_id UUID;
