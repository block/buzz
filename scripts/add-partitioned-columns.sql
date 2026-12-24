-- Add columns to partitioned tables before pgschema apply.
--
-- pgschema cannot add a column to a partitioned table. Its plan adds the
-- column to the parent and then to each partition, which PostgreSQL refuses
-- (SQLSTATE 42809). This file runs migrations 20261209215727 and
-- 20261209224433 for a database that pgschema brings up to date instead,
-- then validates the check (below).
--
-- For the test launchers only: scripts/start-relay-for-tests.sh, which reuses
-- its database, and the populated-upgrade test run it before apply.
-- Deployments apply those migrations instead (docs/database.md, "Retiring a
-- trigger, function, or foreign key"). It does nothing on an empty database or
-- one that already has the column and its validated check.
BEGIN;
SET LOCAL lock_timeout = '5s';
DO $$
BEGIN
    IF to_regclass('events') IS NULL THEN
        RETURN;
    END IF;
    ALTER TABLE events ADD COLUMN IF NOT EXISTS repo_coordinate TEXT;
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conrelid = 'events'::regclass
          AND conname = 'events_repo_coordinate_shape'
    ) THEN
        -- Kept byte for byte as migration 20261209224433 writes it.
ALTER TABLE events ADD CONSTRAINT events_repo_coordinate_shape CHECK (
    repo_coordinate IS NULL
    OR repo_coordinate = ''
    OR repo_coordinate ~ '^(30617:[0-9a-f]{64}:|30618:)[^:]+$'
) NOT VALID;
    END IF;
END $$;
COMMIT;

-- pgschema cannot hold a partitioned table's check at NOT VALID: it plans a
-- drop and re-add on every partition, which PostgreSQL refuses (42P16).
-- Validate in its own transaction, as 0099 does: VALIDATE CONSTRAINT scans
-- under SHARE UPDATE EXCLUSIVE, so writes continue during the scan.
BEGIN;
SET LOCAL lock_timeout = '5s';
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conrelid = to_regclass('events')
          AND conname = 'events_repo_coordinate_shape'
          AND NOT convalidated
    ) THEN
        ALTER TABLE events VALIDATE CONSTRAINT events_repo_coordinate_shape;
    END IF;
END $$;
COMMIT;
