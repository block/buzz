-- Validate 0123's checks. VALIDATE CONSTRAINT scans under SHARE UPDATE
-- EXCLUSIVE, which does not block artifact writes.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';
ALTER TABLE artifact_heads VALIDATE CONSTRAINT artifact_heads_creator_check;
ALTER TABLE artifact_heads VALIDATE CONSTRAINT artifact_heads_purged_is_deleted;
